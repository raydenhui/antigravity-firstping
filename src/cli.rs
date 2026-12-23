use std::collections::BTreeMap;
use std::env;
use std::path::PathBuf;

use crate::agy::{check_cli_settings_byok, AgyClient, AgyError, RealAgyClient};
use crate::config::{default_config_path, default_state_dir, expand_tilde, Config};
use crate::json::{to_json_pretty, JsonValue};
use crate::log::{LogLevel, Logger};
use crate::parser::{parse_usage_output, select_cheapest_model, UsageParseError};
use crate::platform::{self, ProcessLock, Sleeper};
use crate::scheduler::{Scheduler, SleeperDelay, StepOutcome, SystemClock};
use crate::state::{AppState, EndTimeSource, ModelSpec, PoolState};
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

fn load_cfg_and_logger(
    opts: &GlobalOpts,
    default_to_state_log: bool,
) -> Result<(Config, Logger, Option<PathBuf>), String> {
    let (cfg, _) = Config::load_or_default(&opts.config_path)?;
    let level = if opts.verbose {
        LogLevel::Debug
    } else {
        LogLevel::Info
    };
    let log_path = cfg.resolved_log_file().or_else(|| {
        if default_to_state_log {
            Some(opts.state_dir.join("firstping.log"))
        } else {
            None
        }
    });
    let logger = Logger::new(log_path.clone(), level);
    Ok((cfg, logger, log_path))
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

    let (cfg, logger, _log_path) = load_cfg_and_logger(opts, true)?;
    let (state_path, lock_path) = state_paths(opts);
    let _lock = ProcessLock::acquire(&lock_path)?;
    let sleeper = Sleeper::new()?;
    let state = AppState::load(&state_path)?;

    let client = RealAgyClient::new(cfg.agy_bin.clone(), cfg.command_timeout_secs)
        .with_ping_workdir(opts.state_dir.join("ping-workdir"));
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
    let mut as_json = false;
    for a in args {
        match a.as_str() {
            "--dry-run" => dry_run = true,
            "--force-sync" => force_sync = true,
            "--json" => as_json = true,
            "-h" | "--help" => {
                println!(
                    "Usage: antigravity-firstping once [--dry-run] [--force-sync] [--json]\n\n\
                     Executes a single check/trigger pass and exits."
                );
                return Ok(0);
            }
            other => return Err(format!("unknown flag '{}' for `once`", other)),
        }
    }

    let (cfg, logger, _log_path) = load_cfg_and_logger(opts, !dry_run)?;
    let (state_path, lock_path) = state_paths(opts);
    let _lock = if dry_run {
        None
    } else {
        Some(ProcessLock::acquire(&lock_path)?)
    };
    let sleeper = Sleeper::new()?;
    let state = AppState::load(&state_path)?;

    let client = RealAgyClient::new(cfg.agy_bin.clone(), cfg.command_timeout_secs)
        .with_ping_workdir(opts.state_dir.join("ping-workdir"));
    let clock = SystemClock;
    let delay = SleeperDelay(&sleeper);
    let notifier = WebhookNotifier::new(&cfg, &logger);

    let mut sched = Scheduler {
        config: &cfg,
        state_path: state_path.clone(),
        state,
        client: &client,
        clock: &clock,
        delay: &delay,
        logger: &logger,
        notifier: &notifier,
    };

    let (outcome, stats) = sched.run_step(dry_run, force_sync);
    if as_json {
        let next_wakeup_epoch = match outcome {
            StepOutcome::SleepUntil(ts) => Some(ts),
            StepOutcome::Interrupted => None,
        };
        let mut root = BTreeMap::new();
        root.insert("dry_run".to_string(), JsonValue::Bool(dry_run));
        root.insert("force_sync".to_string(), JsonValue::Bool(force_sync));
        root.insert(
            "usage_fetches".to_string(),
            JsonValue::Number(stats.usage_fetches as f64),
        );
        root.insert(
            "pings_sent".to_string(),
            JsonValue::Number(stats.pings_sent as f64),
        );
        root.insert("errors".to_string(), JsonValue::Number(stats.errors as f64));
        root.insert(
            "next_wakeup_epoch".to_string(),
            match next_wakeup_epoch {
                Some(ts) => JsonValue::Number(ts as f64),
                None => JsonValue::Null,
            },
        );
        root.insert(
            "next_wakeup_utc".to_string(),
            match next_wakeup_epoch {
                Some(ts) => JsonValue::String(format_rfc3339_utc(ts)),
                None => JsonValue::Null,
            },
        );
        root.insert(
            "state_path".to_string(),
            JsonValue::String(state_path.display().to_string()),
        );
        println!("{}", to_json_pretty(&JsonValue::Object(root)).trim_end());
    }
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

    let service_summary = platform::query_service_summary();
    let default_log_path = cfg
        .resolved_log_file()
        .unwrap_or_else(|| opts.state_dir.join("firstping.log"));
    let next_wakeup_epoch = crate::scheduler::compute_next_wakeup_utc(&cfg, &st, now);

    if as_json {
        let mut pools_summary = BTreeMap::new();
        for (name, p) in &st.pools {
            let mut m = BTreeMap::new();
            m.insert(
                "bucket_id".to_string(),
                JsonValue::String(p.bucket_id.clone()),
            );
            m.insert(
                "end_time_epoch".to_string(),
                match p.end_time_utc {
                    Some(ts) => JsonValue::Number(ts as f64),
                    None => JsonValue::Null,
                },
            );
            m.insert(
                "end_time_utc".to_string(),
                match p.end_time_utc {
                    Some(ts) => JsonValue::String(format_rfc3339_utc(ts)),
                    None => JsonValue::Null,
                },
            );
            m.insert(
                "end_time_source".to_string(),
                JsonValue::String(p.end_time_source.as_str().to_string()),
            );
            m.insert(
                "remaining_fraction".to_string(),
                match p.remaining_fraction {
                    Some(f) => JsonValue::Number(f),
                    None => JsonValue::Null,
                },
            );
            m.insert(
                "last_ping_epoch".to_string(),
                match p.last_ping_utc {
                    Some(ts) => JsonValue::Number(ts as f64),
                    None => JsonValue::Null,
                },
            );
            m.insert(
                "last_ping_utc".to_string(),
                match p.last_ping_utc {
                    Some(ts) => JsonValue::String(format_rfc3339_utc(ts)),
                    None => JsonValue::Null,
                },
            );
            m.insert(
                "last_ping_model".to_string(),
                match &p.last_ping_model {
                    Some(model) => JsonValue::String(model.clone()),
                    None => JsonValue::Null,
                },
            );
            m.insert(
                "consecutive_failures".to_string(),
                JsonValue::Number(p.consecutive_failures as f64),
            );
            m.insert(
                "last_error".to_string(),
                match &p.last_error {
                    Some(err) => JsonValue::String(err.clone()),
                    None => JsonValue::Null,
                },
            );
            pools_summary.insert(name.clone(), JsonValue::Object(m));
        }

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
            "log_path".to_string(),
            JsonValue::String(default_log_path.display().to_string()),
        );
        root.insert(
            "service".to_string(),
            match service_summary {
                Some(ref s) => JsonValue::String(s.clone()),
                None => JsonValue::Null,
            },
        );
        root.insert(
            "last_usage_fetch_utc".to_string(),
            match st.last_usage_fetch_utc {
                Some(ts) => JsonValue::String(format_rfc3339_utc(ts)),
                None => JsonValue::Null,
            },
        );
        root.insert(
            "next_wakeup_epoch".to_string(),
            match next_wakeup_epoch {
                Some(ts) => JsonValue::Number(ts as f64),
                None => JsonValue::Null,
            },
        );
        root.insert(
            "next_wakeup_utc".to_string(),
            match next_wakeup_epoch {
                Some(ts) => JsonValue::String(format_rfc3339_utc(ts)),
                None => JsonValue::Null,
            },
        );
        root.insert("pools".to_string(), JsonValue::Object(pools_summary));
        root.insert("state".to_string(), st.to_json_value());
        println!("{}", to_json_pretty(&JsonValue::Object(root)).trim_end());
        return Ok(0);
    }

    println!("antigravity-firstping v{}", VERSION);
    println!("Config : {}", opts.config_path.display());
    println!("State  : {}", state_path.display());
    println!("Log    : {}", default_log_path.display());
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
    if let Some(ts) = next_wakeup_epoch {
        println!(
            "Next wakeup     : {} (in {})",
            format_rfc3339_utc(ts),
            format_duration_human((ts - now).max(0))
        );
    }
    if st.sync_consecutive_failures > 0 {
        println!(
            "Sync failures   : {} ({})",
            st.sync_consecutive_failures,
            st.sync_last_error.as_deref().unwrap_or("")
        );
    }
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
    let mut as_json = false;
    for a in args {
        match a.as_str() {
            "--dump-usage" => dump_usage = true,
            "--json" => as_json = true,
            "-h" | "--help" => {
                println!(
                    "Usage: antigravity-firstping doctor [--dump-usage] [--json]\n\n\
                     Verifies official `agy` CLI installation, auth, models, quota parsing, and background service status.\n\
                     Exit codes: 0=ready, 1=error, 2=human login required, 3=agy missing, 4=BYOK conflict."
                );
                return Ok(0);
            }
            other => return Err(format!("unknown flag '{}' for `doctor`", other)),
        }
    }

    let (cfg, _) = Config::load_or_default(&opts.config_path)?;
    let (state_path, lock_path) = state_paths(opts);
    let client = RealAgyClient::new(cfg.agy_bin.clone(), cfg.command_timeout_secs);
    let service_info = platform::query_service_info();

    let byok_active = check_cli_settings_byok();
    let byok_env_present = env::var_os("GEMINI_API_KEY")
        .map(|v| !v.is_empty())
        .unwrap_or(false);

    let mut agy_ok = false;
    let mut agy_version: Option<String> = None;
    let mut agy_error: Option<String> = None;

    let mut auth_skipped = true;
    let mut auth_ok = false;
    let mut logged_in = false;
    let mut auth_detail: Option<String> = None;

    let mut models_skipped = true;
    let mut models_ok = false;
    let mut models_count: usize = 0;
    let mut models_selected: BTreeMap<String, ModelSpec> = BTreeMap::new();
    let mut models_error: Option<String> = None;

    let mut usage_skipped = true;
    let mut usage_ok = false;
    let mut usage_raw_dump: Option<String> = None;
    let mut usage_buckets: Vec<crate::parser::QuotaBucket> = Vec::new();
    let mut usage_error: Option<String> = None;

    let mut ready = false;
    let mut exit_code: i32 = 1;
    let mut next_action = "inspect_usage".to_string();
    let mut human_interaction_required = false;
    let mut human_hint: Option<String> = None;

    let login_hint = "Run `antigravity-firstping login` (desktop) or `antigravity-firstping login --no-browser` (SSH) interactively.";

    match client.agy_version() {
        Ok(ver) => {
            agy_ok = true;
            agy_version = Some(ver);
        }
        Err(AgyError::NotInstalled(msg)) => {
            agy_error = Some(msg);
            exit_code = 3;
            next_action = "install_agy".to_string();
        }
        Err(err) => {
            agy_error = Some(err.to_string());
            exit_code = 1;
            next_action = "inspect_agy".to_string();
        }
    }

    if agy_ok && byok_active {
        exit_code = 4;
        next_action = "remove_byok".to_string();
        human_hint = Some(
            "Remove `\"modelProvider\": \"gemini\"` from ~/.gemini/antigravity-cli/settings.json so `agy` uses subscription quota."
                .to_string(),
        );
    } else if agy_ok {
        auth_skipped = false;
        match client.check_auth() {
            Ok(auth) if auth.byok_active_in_settings => {
                auth_detail = Some(auth.detail.clone());
                exit_code = 4;
                next_action = "remove_byok".to_string();
            }
            Ok(auth) if auth.logged_in => {
                auth_ok = true;
                logged_in = true;
                auth_detail = Some(auth.detail);
            }
            Ok(auth) => {
                logged_in = false;
                auth_detail = Some(auth.detail);
                exit_code = 2;
                next_action = "human_login".to_string();
                human_interaction_required = true;
                human_hint = Some(login_hint.to_string());
            }
            Err(AgyError::AuthRequired(msg)) => {
                auth_detail = Some(msg);
                exit_code = 2;
                next_action = "human_login".to_string();
                human_interaction_required = true;
                human_hint = Some(login_hint.to_string());
            }
            Err(AgyError::ByokOverrideActive(msg)) => {
                auth_detail = Some(msg);
                exit_code = 4;
                next_action = "remove_byok".to_string();
            }
            Err(err) => {
                auth_detail = Some(err.to_string());
                exit_code = 1;
                next_action = "inspect_auth".to_string();
            }
        }
    }

    let now = now_unix_secs();
    if auth_ok {
        models_skipped = false;
        match client.list_models() {
            Ok(models) => {
                models_ok = true;
                models_count = models.len();
                for pool in ["gemini", "claude"] {
                    if cfg.should_track_pool(pool) {
                        if let Some(spec) =
                            select_cheapest_model(pool, &models, cfg.pool_models.get(pool))
                        {
                            models_selected.insert(pool.to_string(), spec);
                        }
                    }
                }
            }
            Err(e) => {
                models_error = Some(e.to_string());
            }
        }

        usage_skipped = false;
        match client.fetch_usage_raw() {
            Ok(raw) => {
                if dump_usage {
                    usage_raw_dump = Some(raw.trim().to_string());
                }
                match parse_usage_output(&raw, now) {
                    Ok(snap) => {
                        usage_ok = true;
                        usage_buckets = snap.buckets.into_values().collect();
                        ready = true;
                        exit_code = 0;
                        next_action = if service_info.manager_available && !service_info.installed {
                            "install_service".to_string()
                        } else {
                            "ready".to_string()
                        };
                    }
                    Err(UsageParseError::AuthRequired(m)) => {
                        usage_error = Some(m);
                        exit_code = 2;
                        next_action = "human_login".to_string();
                        human_interaction_required = true;
                        human_hint = Some(login_hint.to_string());
                    }
                    Err(UsageParseError::ApiKeyModeActive(m)) => {
                        usage_error = Some(m);
                        exit_code = 4;
                        next_action = "remove_byok".to_string();
                    }
                    Err(UsageParseError::Malformed(m)) => {
                        usage_error = Some(m);
                        exit_code = 1;
                        next_action = "inspect_usage".to_string();
                    }
                }
            }
            Err(AgyError::AuthRequired(m)) => {
                usage_error = Some(m);
                exit_code = 2;
                next_action = "human_login".to_string();
                human_interaction_required = true;
                human_hint = Some(login_hint.to_string());
            }
            Err(AgyError::ByokOverrideActive(m)) => {
                usage_error = Some(m);
                exit_code = 4;
                next_action = "remove_byok".to_string();
            }
            Err(e) => {
                usage_error = Some(e.to_string());
                exit_code = 1;
                next_action = "inspect_usage".to_string();
            }
        }
    }

    if as_json {
        let mut agy_obj = BTreeMap::new();
        agy_obj.insert("ok".to_string(), JsonValue::Bool(agy_ok));
        agy_obj.insert(
            "version".to_string(),
            match &agy_version {
                Some(v) => JsonValue::String(v.clone()),
                None => JsonValue::Null,
            },
        );
        agy_obj.insert(
            "error".to_string(),
            match &agy_error {
                Some(e) => JsonValue::String(e.clone()),
                None => JsonValue::Null,
            },
        );

        let mut byok_obj = BTreeMap::new();
        byok_obj.insert("ok".to_string(), JsonValue::Bool(!byok_active));
        byok_obj.insert(
            "model_provider_gemini".to_string(),
            JsonValue::Bool(byok_active),
        );
        byok_obj.insert(
            "env_gemini_api_key_present".to_string(),
            JsonValue::Bool(byok_env_present),
        );

        let mut auth_obj = BTreeMap::new();
        auth_obj.insert("ok".to_string(), JsonValue::Bool(auth_ok));
        auth_obj.insert("logged_in".to_string(), JsonValue::Bool(logged_in));
        auth_obj.insert("skipped".to_string(), JsonValue::Bool(auth_skipped));
        auth_obj.insert(
            "detail".to_string(),
            match &auth_detail {
                Some(d) => JsonValue::String(d.clone()),
                None => JsonValue::Null,
            },
        );

        let mut selected_obj = BTreeMap::new();
        for (pool, spec) in &models_selected {
            let mut m = BTreeMap::new();
            m.insert("model".to_string(), JsonValue::String(spec.model.clone()));
            m.insert(
                "effort".to_string(),
                match &spec.effort {
                    Some(e) => JsonValue::String(e.clone()),
                    None => JsonValue::Null,
                },
            );
            m.insert("source".to_string(), JsonValue::String(spec.source.clone()));
            selected_obj.insert(pool.clone(), JsonValue::Object(m));
        }
        let mut models_obj = BTreeMap::new();
        models_obj.insert("ok".to_string(), JsonValue::Bool(models_ok));
        models_obj.insert("skipped".to_string(), JsonValue::Bool(models_skipped));
        models_obj.insert(
            "count".to_string(),
            JsonValue::Number(models_count as f64),
        );
        models_obj.insert("selected".to_string(), JsonValue::Object(selected_obj));
        models_obj.insert(
            "error".to_string(),
            match &models_error {
                Some(e) => JsonValue::String(e.clone()),
                None => JsonValue::Null,
            },
        );

        let buckets_arr: Vec<JsonValue> = usage_buckets
            .iter()
            .map(|b| {
                let mut m = BTreeMap::new();
                m.insert("pool".to_string(), JsonValue::String(b.pool.clone()));
                m.insert(
                    "bucket_id".to_string(),
                    JsonValue::String(b.bucket_id.clone()),
                );
                m.insert("timer_active".to_string(), JsonValue::Bool(b.timer_active));
                m.insert(
                    "end_time_epoch".to_string(),
                    match b.end_time_utc {
                        Some(ts) => JsonValue::Number(ts as f64),
                        None => JsonValue::Null,
                    },
                );
                m.insert(
                    "end_time_utc".to_string(),
                    match b.end_time_utc {
                        Some(ts) => JsonValue::String(format_rfc3339_utc(ts)),
                        None => JsonValue::Null,
                    },
                );
                m.insert(
                    "remaining_fraction".to_string(),
                    match b.remaining_fraction {
                        Some(f) => JsonValue::Number(f),
                        None => JsonValue::Null,
                    },
                );
                JsonValue::Object(m)
            })
            .collect();

        let mut usage_obj = BTreeMap::new();
        usage_obj.insert("ok".to_string(), JsonValue::Bool(usage_ok));
        usage_obj.insert("skipped".to_string(), JsonValue::Bool(usage_skipped));
        usage_obj.insert("weekly_buckets".to_string(), JsonValue::Array(buckets_arr));
        usage_obj.insert(
            "error".to_string(),
            match &usage_error {
                Some(e) => JsonValue::String(e.clone()),
                None => JsonValue::Null,
            },
        );
        if let Some(raw) = &usage_raw_dump {
            usage_obj.insert("raw".to_string(), JsonValue::String(raw.clone()));
        }

        let mut checks_obj = BTreeMap::new();
        checks_obj.insert("agy_cli".to_string(), JsonValue::Object(agy_obj));
        checks_obj.insert("byok_settings".to_string(), JsonValue::Object(byok_obj));
        checks_obj.insert("auth".to_string(), JsonValue::Object(auth_obj));
        checks_obj.insert("models".to_string(), JsonValue::Object(models_obj));
        checks_obj.insert("usage".to_string(), JsonValue::Object(usage_obj));
        checks_obj.insert("service".to_string(), service_info.to_json_value());

        let mut root = BTreeMap::new();
        root.insert("ready".to_string(), JsonValue::Bool(ready));
        root.insert("exit_code".to_string(), JsonValue::Number(exit_code as f64));
        root.insert("next_action".to_string(), JsonValue::String(next_action));
        root.insert(
            "human_interaction_required".to_string(),
            JsonValue::Bool(human_interaction_required),
        );
        root.insert(
            "human_hint".to_string(),
            match &human_hint {
                Some(h) => JsonValue::String(h.clone()),
                None => JsonValue::Null,
            },
        );
        root.insert(
            "config_path".to_string(),
            JsonValue::String(opts.config_path.display().to_string()),
        );
        root.insert(
            "state_path".to_string(),
            JsonValue::String(state_path.display().to_string()),
        );
        root.insert(
            "lock_path".to_string(),
            JsonValue::String(lock_path.display().to_string()),
        );
        root.insert("checks".to_string(), JsonValue::Object(checks_obj));

        println!("{}", to_json_pretty(&JsonValue::Object(root)).trim_end());
        return Ok(exit_code);
    }

    println!("Running antigravity-firstping diagnostics...\n");
    println!("Config path : {}", opts.config_path.display());
    println!("State path  : {}", state_path.display());
    println!("Lock path   : {}", lock_path.display());

    if let Some(ref ver) = agy_version {
        println!("[OK] agy CLI       : {}", ver);
    } else if let Some(ref err) = agy_error {
        println!("[FAIL] agy CLI     : {}", err);
    }

    if byok_active {
        println!("[WARN] BYOK setting: `modelProvider: \"gemini\"` is enabled in ~/.gemini/antigravity-cli/settings.json");
    } else {
        println!("[OK] BYOK settings : subscription auth (not overridden by modelProvider)");
    }

    if byok_env_present {
        println!("[INFO] GEMINI_API_KEY is exported in your shell; firstping strips it from `agy` child runs.");
    }

    if auth_skipped {
        println!("[SKIP] Auth status : skipped");
    } else if auth_ok {
        println!(
            "[OK] Auth status   : {}",
            auth_detail.as_deref().unwrap_or("authenticated")
        );
    } else {
        println!(
            "[FAIL] Auth status : {}",
            auth_detail.as_deref().unwrap_or("not authenticated")
        );
    }

    if !models_skipped {
        if models_ok {
            println!("[OK] Models found  : {}", models_count);
            for pool in ["gemini", "claude"] {
                if cfg.should_track_pool(pool) {
                    if let Some(spec) = models_selected.get(pool) {
                        println!(
                            "     - {} cheapest: {} (effort={:?}, source={})",
                            pool, spec.model, spec.effort, spec.source
                        );
                    } else {
                        println!("     - {} cheapest: none available on this plan", pool);
                    }
                }
            }
        } else if let Some(ref err) = models_error {
            println!("[WARN] `agy models`: {}", err);
        }
    }

    if !usage_skipped {
        if let Some(ref raw) = usage_raw_dump {
            println!("\n--- Raw `agy usage --json` ---\n{}\n---", raw);
        }
        if usage_ok {
            println!("[OK] Weekly buckets: {}", usage_buckets.len());
            for b in &usage_buckets {
                let status_s = match b.end_time_utc {
                    Some(ts) => format!(
                        "active until {} (in {})",
                        format_rfc3339_utc(ts),
                        format_duration_human((ts - now).max(0))
                    ),
                    None => "no timer started yet".to_string(),
                };
                println!("     - {} ({}): {}", b.pool, b.bucket_id, status_s);
            }
        } else if let Some(ref err) = usage_error {
            println!("[FAIL] Usage check : {}", err);
        }
    }

    if service_info.supported {
        let mgr = service_info.manager_display_name();
        if service_info.installed {
            println!(
                "[INFO] {}: installed (active={}, enabled={})",
                mgr, service_info.active, service_info.enabled
            );
        } else if service_info.manager_available {
            println!("[INFO] {}: not installed", mgr);
        } else {
            println!("[INFO] {}: unavailable in this environment", mgr);
        }
    }
    if let Some(ref linger) = service_info.linger {
        println!("[INFO] loginctl Linger: {}", linger);
    }

    println!("\nNext step: {}", human_next_step(&next_action, &human_hint));
    Ok(exit_code)
}

fn human_next_step(next_action: &str, hint: &Option<String>) -> String {
    if let Some(h) = hint {
        return h.clone();
    }
    match next_action {
        "install_agy" => "Install the official Antigravity CLI (`agy` v1.5.22+) and ensure it is on PATH.".to_string(),
        "remove_byok" => "Remove `modelProvider` from ~/.gemini/antigravity-cli/settings.json.".to_string(),
        "human_login" => "Run `antigravity-firstping login` (or `login --no-browser` over SSH).".to_string(),
        "install_service" => "Run `antigravity-firstping service install` to enable automatic background startup.".to_string(),
        "ready" => "Environment is ready. Run `antigravity-firstping status` to inspect timers or `antigravity-firstping run` to start.".to_string(),
        _ => "Review the failing check above and re-run `antigravity-firstping doctor --dump-usage`.".to_string(),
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

struct ServiceFlags {
    cron: bool,
    every_mins: u32,
    as_json: bool,
    help: bool,
}

fn parse_service_flags(sub: &str, args: &[String], allow_json: bool) -> Result<ServiceFlags, String> {
    let mut cron = false;
    let mut every_mins = platform::cron::DEFAULT_CRON_INTERVAL_MINS;
    let mut every_set = false;
    let mut as_json = false;
    let mut help = false;

    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--cron" => cron = true,
            "--every" => {
                i += 1;
                let val = args
                    .get(i)
                    .ok_or_else(|| "--every requires an integer argument (1..=60)".to_string())?;
                every_mins = val
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --every value '{}' (expected 1..=60)", val))?;
                every_set = true;
            }
            _ if a.starts_with("--every=") => {
                let val = &a["--every=".len()..];
                every_mins = val
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --every value '{}' (expected 1..=60)", val))?;
                every_set = true;
            }
            "--json" if allow_json => as_json = true,
            "-h" | "--help" => help = true,
            other => return Err(format!("unknown flag '{}' for `service {}`", other, sub)),
        }
        i += 1;
    }

    if every_set && !cron {
        return Err("--every requires --cron".to_string());
    }
    if every_set && !matches!(sub, "print" | "install") {
        return Err(format!("--every is only supported with `service print --cron` or `service install --cron`"));
    }

    Ok(ServiceFlags {
        cron,
        every_mins,
        as_json,
        help,
    })
}

fn cmd_service(opts: &GlobalOpts, args: &[String]) -> Result<i32, String> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    let rest = if args.len() > 1 { &args[1..] } else { &[] };
    let exe_path = env::current_exe().map_err(|e| format!("failed to resolve binary path: {}", e))?;

    match sub {
        "print" => {
            let flags = parse_service_flags("print", rest, false)?;
            if flags.help {
                println!(
                    "Usage: antigravity-firstping service print [--cron [--every <MIN>]]"
                );
                return Ok(0);
            }
            let path_env = env::var("PATH").ok();
            if flags.cron {
                let entry = platform::cron::render_cron_entry(
                    &exe_path,
                    &opts.config_path,
                    &opts.state_dir,
                    path_env.as_deref(),
                    flags.every_mins,
                )?;
                println!("{}", entry);
            } else {
                println!(
                    "{}",
                    platform::render_service_definition(
                        &exe_path,
                        &opts.config_path,
                        &opts.state_dir,
                        path_env.as_deref()
                    )
                );
            }
            Ok(0)
        }
        "install" => {
            let flags = parse_service_flags("install", rest, false)?;
            if flags.help {
                println!(
                    "Usage: antigravity-firstping service install [--cron [--every <MIN>]]"
                );
                return Ok(0);
            }
            if !opts.config_path.exists() {
                Config::default().save_pretty(&opts.config_path)?;
                println!("Created default config at {}", opts.config_path.display());
            }
            let (cfg, _) = Config::load_or_default(&opts.config_path)?;
            let msg = if flags.cron {
                platform::cron::install_cron_service(
                    &exe_path,
                    &opts.config_path,
                    &opts.state_dir,
                    &cfg.agy_bin,
                    flags.every_mins,
                )?
            } else {
                platform::install_service(
                    &exe_path,
                    &opts.config_path,
                    &opts.state_dir,
                    &cfg.agy_bin,
                )?
            };
            println!("{}", msg);
            Ok(0)
        }
        "uninstall" => {
            let flags = parse_service_flags("uninstall", rest, false)?;
            if flags.help {
                println!("Usage: antigravity-firstping service uninstall [--cron]");
                return Ok(0);
            }
            let msg = if flags.cron {
                platform::cron::uninstall_cron_service()?
            } else {
                platform::uninstall_service()?
            };
            println!("{}", msg);
            Ok(0)
        }
        "status" => {
            let flags = parse_service_flags("status", rest, true)?;
            if flags.help {
                println!("Usage: antigravity-firstping service status [--cron] [--json]");
                return Ok(0);
            }
            if flags.as_json {
                let info = if flags.cron {
                    platform::cron::query_cron_info()
                } else {
                    platform::query_service_info()
                };
                println!("{}", to_json_pretty(&info.to_json_value()).trim_end());
            } else {
                let msg = if flags.cron {
                    platform::cron::cron_service_status()?
                } else {
                    platform::service_status()?
                };
                println!("{}", msg);
            }
            Ok(0)
        }
        "-h" | "--help" => {
            println!(
                "Usage: antigravity-firstping service <install | uninstall | status [--json] | print> [--cron [--every <MIN>]]"
            );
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
    login [--no-browser]                    Sign in via official `agy login`
    run                                     Run the zero-CPU sleep daemon in foreground
    once [--dry-run] [--force-sync] [--json]
                                            Execute one check/trigger cycle and exit
    status [--refresh] [--json]             Show stored timers (0 server calls unless --refresh)
    doctor [--dump-usage] [--json]          Check `agy`, auth, models, parser, and service status
                                            (exit: 0=ready, 2=login required, 3=agy missing, 4=BYOK)
    config <init [--force] | show>          Initialize or inspect config.json
    service <install|uninstall|status [--json]|print> [--cron [--every <MIN>]]
                                            Manage user-space auto-start (systemd, launchd, Task Scheduler, or cron)

GLOBAL OPTIONS:
    --config <PATH>                         Override config file path
    --state-dir <PATH>                      Override state/lock directory
    -v, --verbose                           Enable debug logging
    -V, --version                           Print version
    -h, --help                              Print this help message"
    );
}
