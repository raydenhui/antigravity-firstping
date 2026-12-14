use std::collections::BTreeMap;
use std::env;
use std::path::PathBuf;

use crate::agy::{check_cli_settings_byok, AgyClient, RealAgyClient};
use crate::config::{default_config_path, default_state_dir, expand_tilde, Config};
use crate::json::{to_json_pretty, JsonValue};
use crate::log::{LogLevel, Logger};
use crate::parser::select_cheapest_model;
use crate::platform::{self, ProcessLock, Sleeper};
use crate::scheduler::{Scheduler, SleeperDelay, StepOutcome, SystemClock};
use crate::state::{AppState, EndTimeSource, PoolState};
use crate::time_util::{format_duration_human, format_rfc3339_utc, now_unix_secs};
use crate::webhook::WebhookNotifier;

const VERSION: &str = env!("CARGO_PKG_VERSION");

struct GlobalOpts {
    config_path: PathBuf,
    state_dir: PathBuf,
    verbose: bool,
}

pub fn run_from_env() -> i32 {
    let args: Vec<String> = env::args().skip(1).collect();
    match execute(&args) {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("error: {}", msg);
            1
        }
    }
}

fn execute(raw_args: &[String]) -> Result<i32, String> {
    let mut config_override: Option<PathBuf> = None;
    let mut state_override: Option<PathBuf> = None;
    let mut verbose = false;
    let mut rest: Vec<String> = Vec::new();

    let mut i = 0;
    while i < raw_args.len() {
        let a = &raw_args[i];
        match a.as_str() {
            "-h" | "--help" => {
                if rest.is_empty() {
                    print_help();
                    return Ok(0);
                }
                rest.push(a.clone());
            }
            "-V" | "--version" => {
                println!("antigravity-firstping {}", VERSION);
                return Ok(0);
            }
            "--verbose" | "-v" => {
                verbose = true;
            }
            "--config" => {
                i += 1;
                let val = raw_args
                    .get(i)
                    .ok_or_else(|| "--config requires a path argument".to_string())?;
                config_override = Some(expand_tilde(val));
            }
            "--state-dir" => {
                i += 1;
                let val = raw_args
                    .get(i)
                    .ok_or_else(|| "--state-dir requires a path argument".to_string())?;
                state_override = Some(expand_tilde(val));
            }
            _ if a.starts_with("--config=") => {
                config_override = Some(expand_tilde(&a["--config=".len()..]));
            }
            _ if a.starts_with("--state-dir=") => {
                state_override = Some(expand_tilde(&a["--state-dir=".len()..]));
            }
            _ => rest.push(a.clone()),
        }
        i += 1;
    }

    if rest.is_empty() {
        print_help();
        return Ok(0);
    }

    let opts = GlobalOpts {
        config_path: config_override.unwrap_or_else(default_config_path),
        state_dir: state_override.unwrap_or_else(default_state_dir),
        verbose,
    };

    let subcmd = rest[0].as_str();
    let sub_args = &rest[1..];

    match subcmd {
        "login" => cmd_login(&opts, sub_args),
        "run" => cmd_run(&opts, sub_args),
        "once" => cmd_once(&opts, sub_args),
        "status" => cmd_status(&opts, sub_args),
        "doctor" => cmd_doctor(&opts, sub_args),
        "config" => cmd_config(&opts, sub_args),
        "service" => cmd_service(&opts, sub_args),
        "help" => {
            print_help();
            Ok(0)
        }
        other => Err(format!(
            "unknown subcommand '{}'. Run `antigravity-firstping --help`.",
            other
        )),
    }
}

fn load_cfg_and_logger(opts: &GlobalOpts) -> Result<(Config, Logger), String> {
    let (cfg, _) = Config::load_or_default(&opts.config_path)?;
    let level = if opts.verbose {
        LogLevel::Debug
    } else {
        LogLevel::Info
    };
    let logger = Logger::new(cfg.resolved_log_file(), level);
    Ok((cfg, logger))
}

fn state_paths(opts: &GlobalOpts) -> (PathBuf, PathBuf) {
    (
        opts.state_dir.join("state.json"),
        opts.state_dir.join("run.lock"),
    )
}

fn cmd_login(opts: &GlobalOpts, args: &[String]) -> Result<i32, String> {
    let mut no_browser = false;
    for a in args {
        match a.as_str() {
            "--no-browser" => no_browser = true,
            "-h" | "--help" => {
                println!(
                    "Usage: antigravity-firstping login [--no-browser]\n\n\
                     Signs in via the official `agy login` CLI flow."
                );
                return Ok(0);
            }
            other => return Err(format!("unknown flag '{}' for `login`", other)),
        }
    }

    let (cfg, _) = Config::load_or_default(&opts.config_path)?;
    let client = RealAgyClient::new(cfg.agy_bin.clone(), cfg.command_timeout_secs);
    client.run_login(no_browser).map_err(|e| e.to_string())?;

    let status = client.check_auth().map_err(|e| e.to_string())?;
    if status.byok_active_in_settings {
        println!(
            "Warning: `modelProvider: \"gemini\"` is set in ~/.gemini/antigravity-cli/settings.json.\n\
             Remove `modelProvider` so `agy` uses your subscription quota instead of a Gemini API key."
        );
    }
    if status.logged_in {
        println!("Login verified: {}", status.detail);
        Ok(0)
    } else {
        Err(format!("login did not succeed: {}", status.detail))
    }
}

fn cmd_run(opts: &GlobalOpts, args: &[String]) -> Result<i32, String> {
    for a in args {
        match a.as_str() {
            "-h" | "--help" => {
                println!(
                    "Usage: antigravity-firstping run\n\n\
                     Runs the low-footprint user-space daemon until SIGTERM or SIGINT."
                );
                return Ok(0);
            }
            other => return Err(format!("unknown flag '{}' for `run`", other)),
        }
    }

    let (cfg, logger) = load_cfg_and_logger(opts)?;
    let (state_path, lock_path) = state_paths(opts);
    let _lock = ProcessLock::acquire(&lock_path)?;
    let sleeper = Sleeper::new()?;
    let state = AppState::load(&state_path)?;

    let client = RealAgyClient::new(cfg.agy_bin.clone(), cfg.command_timeout_secs);
    let clock = SystemClock;
    let delay = SleeperDelay(&sleeper);
    let notifier = WebhookNotifier::new(&cfg, &logger);

    logger.info(&format!(
        "antigravity-firstping {} started (pid={}, state={})",
        VERSION,
        std::process::id(),
        state_path.display()
    ));

    let mut sched = Scheduler {
        config: &cfg,
        state_path,
        state,
        client: &client,
        clock: &clock,
        delay: &delay,
        logger: &logger,
        notifier: &notifier,
    };

    loop {
        if sleeper.is_shutdown_requested() {
            break;
        }
        let (outcome, _) = sched.run_step(false, false);
        match outcome {
            StepOutcome::Interrupted => break,
            StepOutcome::SleepUntil(target_utc) => {
                if !sleeper.sleep_until_utc(target_utc) {
                    break;
                }
            }
        }
    }

    logger.info("shutdown signal received; exiting cleanly");
    Ok(0)
}

fn cmd_once(opts: &GlobalOpts, args: &[String]) -> Result<i32, String> {
    let mut dry_run = false;
    let mut force_sync = false;
    for a in args {
        match a.as_str() {
            "--dry-run" => dry_run = true,
            "--force-sync" => force_sync = true,
            "-h" | "--help" => {
                println!(
                    "Usage: antigravity-firstping once [--dry-run] [--force-sync]\n\n\
                     Executes a single check/trigger pass and exits."
                );
                return Ok(0);
            }
            other => return Err(format!("unknown flag '{}' for `once`", other)),
        }
    }

    let (cfg, logger) = load_cfg_and_logger(opts)?;
    let (state_path, lock_path) = state_paths(opts);
    let _lock = if dry_run {
        None
    } else {
        Some(ProcessLock::acquire(&lock_path)?)
    };
    let sleeper = Sleeper::new()?;
    let state = AppState::load(&state_path)?;

    let client = RealAgyClient::new(cfg.agy_bin.clone(), cfg.command_timeout_secs);
    let clock = SystemClock;
    let delay = SleeperDelay(&sleeper);
    let notifier = WebhookNotifier::new(&cfg, &logger);

    let mut sched = Scheduler {
        config: &cfg,
        state_path,
        state,
        client: &client,
        clock: &clock,
        delay: &delay,
        logger: &logger,
        notifier: &notifier,
    };

    let (_outcome, stats) = sched.run_step(dry_run, force_sync);
    if stats.errors > 0 && stats.pings_sent == 0 && stats.usage_fetches == 0 {
        return Ok(1);
    }
    Ok(0)
}

fn cmd_status(opts: &GlobalOpts, args: &[String]) -> Result<i32, String> {
    let mut refresh = false;
    let mut as_json = false;
    for a in args {
        match a.as_str() {
            "--refresh" => refresh = true,
            "--json" => as_json = true,
            "-h" | "--help" => {
                println!(
                    "Usage: antigravity-firstping status [--refresh] [--json]\n\n\
                     Displays stored timer status without contacting the server unless --refresh is passed."
                );
                return Ok(0);
            }
            other => return Err(format!("unknown flag '{}' for `status`", other)),
        }
    }

    let (cfg, _) = Config::load_or_default(&opts.config_path)?;
    let (state_path, lock_path) = state_paths(opts);
    let mut st = AppState::load(&state_path)?;
    let now = now_unix_secs();

    if refresh {
        let client = RealAgyClient::new(cfg.agy_bin.clone(), cfg.command_timeout_secs);
        let snap = client.fetch_usage(now).map_err(|e| e.to_string())?;
        st.last_usage_fetch_utc = Some(now);
        st.needs_usage_sync = false;
        for (pool, bucket) in snap.buckets {
            if !cfg.should_track_pool(&pool) {
                continue;
            }
            let entry = st
                .pools
                .entry(pool)
                .or_insert_with(|| PoolState::new(bucket.bucket_id.clone()));
            entry.bucket_id = bucket.bucket_id;
            entry.remaining_fraction = bucket.remaining_fraction;
            entry.end_time_utc = bucket.end_time_utc;
            entry.end_time_source = if bucket.timer_active {
                EndTimeSource::Server
            } else {
                EndTimeSource::None
            };
        }
        // Only persist refreshed state if no daemon currently holds the lock.
        if let Ok(_lock) = ProcessLock::acquire(&lock_path) {
            let _ = st.save_atomic(&state_path);
        }
    }

    let service_summary = platform::query_systemd_summary();

    if as_json {
        let mut root = BTreeMap::new();
        root.insert(
            "config_path".to_string(),
            JsonValue::String(opts.config_path.display().to_string()),
        );
        root.insert(
            "state_path".to_string(),
            JsonValue::String(state_path.display().to_string()),
        );
        root.insert(
            "service".to_string(),
            match service_summary {
                Some(ref s) => JsonValue::String(s.clone()),
                None => JsonValue::Null,
            },
        );
        root.insert("state".to_string(), st.to_json_value());
        println!("{}", to_json_pretty(&JsonValue::Object(root)).trim_end());
        return Ok(0);
    }

    println!("antigravity-firstping v{}", VERSION);
    println!("Config : {}", opts.config_path.display());
    println!("State  : {}", state_path.display());
    if let Some(svc) = service_summary {
        println!("Service: {}", svc);
    }
    println!(
        "Last usage fetch: {}",
        match st.last_usage_fetch_utc {
            Some(ts) => format!(
                "{} ({} ago)",
                format_rfc3339_utc(ts),
                format_duration_human((now - ts).max(0))
            ),
            None => "never".to_string(),
        }
    );
    if st.needs_usage_sync {
        let next_sync = st
            .last_usage_fetch_utc
            .map(|t| t + cfg.min_usage_fetch_interval_secs)
            .unwrap_or(now)
            .max(now);
        println!(
            "Deferred sync   : pending until {}",
            format_rfc3339_utc(next_sync)
        );
    }

    if st.pools.is_empty() {
        println!("\nNo weekly pools recorded yet. Run `antigravity-firstping once` or start the service.");
    } else {
        println!("\nTracked Weekly Pools:");
        for (name, p) in &st.pools {
            let end_desc = match p.end_time_utc {
                Some(ts) if ts > now => format!(
                    "{} (in {}, source={})",
                    format_rfc3339_utc(ts),
                    format_duration_human(ts - now),
                    p.end_time_source.as_str()
                ),
                Some(ts) => format!(
                    "{} (EXPIRED {} ago, source={})",
                    format_rfc3339_utc(ts),
                    format_duration_human(now - ts),
                    p.end_time_source.as_str()
                ),
                None => "not started".to_string(),
            };
            let rem_pct = p
                .remaining_fraction
                .map(|f| format!("{:.1}%", f * 100.0))
                .unwrap_or_else(|| "unknown".to_string());
            println!("  - {} ({})", name, p.bucket_id);
            println!("      End time : {}", end_desc);
            println!("      Remaining: {}", rem_pct);
            if let Some(lp) = p.last_ping_utc {
                println!(
                    "      Last ping: {} via {}",
                    format_rfc3339_utc(lp),
                    p.last_ping_model.as_deref().unwrap_or("unknown")
                );
            }
            if p.consecutive_failures > 0 {
                println!(
                    "      Failures : {} ({})",
                    p.consecutive_failures,
                    p.last_error.as_deref().unwrap_or("")
                );
            }
        }
    }

    Ok(0)
}

fn cmd_doctor(opts: &GlobalOpts, args: &[String]) -> Result<i32, String> {
    let mut dump_usage = false;
    for a in args {
        match a.as_str() {
            "--dump-usage" => dump_usage = true,
            "-h" | "--help" => {
                println!(
                    "Usage: antigravity-firstping doctor [--dump-usage]\n\n\
                     Verifies official `agy` CLI installation, auth, models, quota parsing, and systemd user status."
                );
                return Ok(0);
            }
            other => return Err(format!("unknown flag '{}' for `doctor`", other)),
        }
    }

    let (cfg, _) = Config::load_or_default(&opts.config_path)?;
    let (state_path, lock_path) = state_paths(opts);
    let client = RealAgyClient::new(cfg.agy_bin.clone(), cfg.command_timeout_secs);
    let mut ok = true;

    println!("Running antigravity-firstping diagnostics...\n");
    println!("Config path : {}", opts.config_path.display());
    println!("State path  : {}", state_path.display());
    println!("Lock path   : {}", lock_path.display());

    match client.agy_version() {
        Ok(ver) => println!("[OK] agy CLI       : {}", ver),
        Err(e) => {
            ok = false;
            println!("[FAIL] agy CLI     : {}", e);
        }
    }

    if check_cli_settings_byok() {
        ok = false;
        println!("[WARN] BYOK setting: `modelProvider: \"gemini\"` is enabled in ~/.gemini/antigravity-cli/settings.json");
    } else {
        println!("[OK] BYOK settings : subscription auth (not overridden by modelProvider)");
    }

    if env::var_os("GEMINI_API_KEY")
        .map(|v| !v.is_empty())
        .unwrap_or(false)
    {
        println!("[INFO] GEMINI_API_KEY is exported in your shell; firstping strips it from `agy` child runs.");
    }

    match client.check_auth() {
        Ok(auth) if auth.logged_in => {
            println!("[OK] Auth status   : {}", auth.detail);
        }
        Ok(auth) => {
            ok = false;
            println!("[FAIL] Auth status : {}", auth.detail);
        }
        Err(e) => {
            ok = false;
            println!("[FAIL] Auth status : {}", e);
        }
    }

    match client.list_models() {
        Ok(models) => {
            println!("[OK] Models found  : {}", models.len());
            for pool in ["gemini", "claude"] {
                if cfg.should_track_pool(pool) {
                    if let Some(spec) =
                        select_cheapest_model(pool, &models, cfg.pool_models.get(pool))
                    {
                        println!(
                            "     - {} cheapest: {} (effort={:?}, source={})",
                            pool, spec.model, spec.effort, spec.source
                        );
                    } else {
                        println!("     - {} cheapest: none available on this plan", pool);
                    }
                }
            }
        }
        Err(e) => {
            println!("[WARN] `agy models`: {}", e);
        }
    }

    let now = now_unix_secs();
    match client.fetch_usage_raw() {
        Ok(raw) => {
            if dump_usage {
                println!("\n--- Raw `agy usage --json` ---\n{}\n---", raw.trim());
            }
            match crate::parser::parse_usage_output(&raw, now) {
                Ok(snap) => {
                    println!("[OK] Weekly buckets: {}", snap.buckets.len());
                    for (pool, b) in snap.buckets {
                        let status_s = match b.end_time_utc {
                            Some(ts) => format!(
                                "active until {} (in {})",
                                format_rfc3339_utc(ts),
                                format_duration_human((ts - now).max(0))
                            ),
                            None => "no timer started yet".to_string(),
                        };
                        println!("     - {} ({}): {}", pool, b.bucket_id, status_s);
                    }
                }
                Err(e) => {
                    ok = false;
                    println!("[FAIL] Parse usage : {:?}", e);
                }
            }
        }
        Err(e) => {
            ok = false;
            println!("[FAIL] Fetch usage : {}", e);
        }
    }

    if let Some(svc) = platform::query_systemd_summary() {
        println!("[INFO] systemd --user: {}", svc);
    }
    if let Some(linger) = platform::check_linger_status() {
        println!("[INFO] loginctl Linger: {}", linger);
    }

    if ok {
        Ok(0)
    } else {
        Ok(1)
    }
}

fn cmd_config(opts: &GlobalOpts, args: &[String]) -> Result<i32, String> {
    let sub = args.first().map(String::as_str).unwrap_or("show");
    match sub {
        "init" => {
            let force = args.iter().any(|a| a == "--force");
            if opts.config_path.exists() && !force {
                return Err(format!(
                    "config '{}' already exists (pass --force to overwrite)",
                    opts.config_path.display()
                ));
            }
            let cfg = Config::default();
            cfg.save_pretty(&opts.config_path)?;
            println!("Wrote default config to {}", opts.config_path.display());
            Ok(0)
        }
        "show" => {
            let (cfg, existed) = Config::load_or_default(&opts.config_path)?;
            println!(
                "# Source: {} ({})",
                opts.config_path.display(),
                if existed { "file" } else { "built-in defaults" }
            );
            println!("{}", to_json_pretty(&cfg.to_json_value()).trim_end());
            Ok(0)
        }
        "-h" | "--help" => {
            println!("Usage: antigravity-firstping config <init [--force] | show>");
            Ok(0)
        }
        other => Err(format!("unknown `config` subcommand '{}'", other)),
    }
}

fn cmd_service(opts: &GlobalOpts, args: &[String]) -> Result<i32, String> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    let exe_path = env::current_exe().map_err(|e| format!("failed to resolve binary path: {}", e))?;

    match sub {
        "print" => {
            let path_env = env::var("PATH").ok();
            println!(
                "{}",
                platform::render_systemd_unit(
                    &exe_path,
                    &opts.config_path,
                    &opts.state_dir,
                    path_env.as_deref()
                )
            );
            Ok(0)
        }
        "install" => {
            if !opts.config_path.exists() {
                Config::default().save_pretty(&opts.config_path)?;
                println!("Created default config at {}", opts.config_path.display());
            }
            let msg = platform::install_systemd_service(
                &exe_path,
                &opts.config_path,
                &opts.state_dir,
            )?;
            println!("{}", msg);
            Ok(0)
        }
        "uninstall" => {
            let msg = platform::uninstall_systemd_service()?;
            println!("{}", msg);
            Ok(0)
        }
        "status" => {
            let msg = platform::systemd_service_status()?;
            println!("{}", msg);
            Ok(0)
        }
        "-h" | "--help" => {
            println!("Usage: antigravity-firstping service <install | uninstall | status | print>");
            Ok(0)
        }
        other => Err(format!("unknown `service` subcommand '{}'", other)),
    }
}

fn print_help() {
    println!(
        "\
antigravity-firstping {VERSION}
Ultra-lightweight user-space daemon to trigger the first minimal Antigravity
prompt right after each weekly quota window expires.

USAGE:
    antigravity-firstping [GLOBAL OPTIONS] <COMMAND> [ARGS]

COMMANDS:
    login [--no-browser]              Sign in via official `agy login`
    run                               Run the zero-CPU sleep daemon in foreground
    once [--dry-run] [--force-sync]   Execute one check/trigger cycle and exit
    status [--refresh] [--json]       Show stored timers (0 server calls unless --refresh)
    doctor [--dump-usage]             Check `agy`, auth, models, usage parser, and systemd
    config <init [--force] | show>    Initialize or inspect config.json
    service <install|uninstall|status|print>
                                      Manage user-space systemd --user auto-start (Linux)

GLOBAL OPTIONS:
    --config <PATH>                   Override config file path
    --state-dir <PATH>                Override state/lock directory
    -v, --verbose                     Enable debug logging
    -V, --version                     Print version
    -h, --help                        Print this help message"
    );
}
