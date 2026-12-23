use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use antigravity_firstping::json::{parse_json, to_json_compact, JsonValue};
use antigravity_firstping::platform::ProcessLock;

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_antigravity-firstping")
}

fn json_string_literal(s: &str) -> String {
    to_json_compact(&JsonValue::String(s.to_string()))
}

struct TestSandbox {
    root: PathBuf,
    call_log: PathBuf,
    config_path: PathBuf,
    state_dir: PathBuf,
}

impl TestSandbox {
    fn new(name: &str, usage_json: &str) -> Self {
        let uniq = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("firstping_it_{}_{}", name, uniq));
        fs::create_dir_all(&root).unwrap();

        let call_log = root.join("agy_calls.log");
        let ping_pwd = root.join("ping_pwd.txt");
        let usage_file = root.join("mock_usage.json");
        let config_path = root.join("config.json");
        let state_dir = root.join("state");

        fs::write(&usage_file, usage_json).unwrap();

        #[cfg(unix)]
        let mock_agy = {
            let path = root.join("mock_agy.sh");
            let script = format!(
                r#"#!/bin/sh
set -eu
echo "$*" >> "{log}"
case "${{1:-}}" in
  --version)
    echo "agy 1.5.24"
    exit 0
    ;;
  login)
    if [ "${{2:-}}" = "--status" ]; then
      echo "W1215 01:25:51.043173       1 composite_token_storage.go:699] Failed to load stored token from keyring, falling back to file: The name org.freedesktop.secrets was not provided by any .service files" >&2
      echo "Logged in as test@gmail.com (Google AI Pro)"
      exit 0
    fi
    exit 0
    ;;
  models)
    cat <<'MODELS'
gemini-4-neon-xhigh       Gemini 4 Neon (XHigh)
gemini-4-hydrogen-medium  Gemini 4 Hydrogen (Medium)
gemini-4-hydrogen-low     Gemini 4 Hydrogen (Low)
gemini-pro-orchestrator   Orchestrator (Carbon)
claude-sonnet-5-5         Claude Sonnet 5.5
MODELS
    exit 0
    ;;
  usage)
    cat "{usage}"
    exit 0
    ;;
  -p)
    # Verify billing safety flags are present
    case "$*" in
      *useG1Credits*--disable-slash-commands*|*--disable-slash-commands*useG1Credits*) ;;
      *)
        echo '{{"status":"ERROR","error":"missing safety flags"}}'
        exit 1
        ;;
    esac
    pwd > "{ping_pwd}"
    echo '{{"conversation_id":"conv-it-001","status":"SUCCESS","response":"ok","usage":{{"total_tokens":42}}}}'
    exit 0
    ;;
  *)
    echo "unexpected args: $*" >&2
    exit 2
    ;;
esac
"#,
                log = call_log.display(),
                usage = usage_file.display(),
                ping_pwd = ping_pwd.display(),
            );
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, PermissionsExt::from_mode(0o755)).unwrap();
            path
        };

        #[cfg(windows)]
        let mock_agy = {
            let path = root.join("mock_agy.cmd");
            let script = format!(
                "@echo off\r\n\
>> \"{log}\" echo %*\r\n\
if \"%~1\"==\"--version\" goto :do_version\r\n\
if \"%~1\"==\"login\" goto :do_login\r\n\
if \"%~1\"==\"models\" goto :do_models\r\n\
if \"%~1\"==\"usage\" goto :do_usage\r\n\
if \"%~1\"==\"-p\" goto :do_ping\r\n\
echo unexpected args: %* 1>&2\r\n\
exit /b 2\r\n\
:do_version\r\n\
echo agy 1.5.24\r\n\
exit /b 0\r\n\
:do_login\r\n\
if \"%~2\"==\"--status\" (\r\n\
  echo W1215 01:25:51.043173       1 composite_token_storage.go:699] Failed to load stored token from keyring, falling back to file: The name org.freedesktop.secrets was not provided by any .service files 1>&2\r\n\
  echo Logged in as test@gmail.com ^(Google AI Pro^)\r\n\
)\r\n\
exit /b 0\r\n\
:do_models\r\n\
echo gemini-4-neon-xhigh       Gemini 4 Neon ^(XHigh^)\r\n\
echo gemini-4-hydrogen-medium  Gemini 4 Hydrogen ^(Medium^)\r\n\
echo gemini-4-hydrogen-low     Gemini 4 Hydrogen ^(Low^)\r\n\
echo gemini-pro-orchestrator   Orchestrator ^(Carbon^)\r\n\
echo claude-sonnet-5-5         Claude Sonnet 5.5\r\n\
exit /b 0\r\n\
:do_usage\r\n\
type \"{usage}\"\r\n\
exit /b 0\r\n\
:do_ping\r\n\
> \"{ping_pwd}\" cd\r\n\
echo {{\"conversation_id\":\"conv-it-001\",\"status\":\"SUCCESS\",\"response\":\"ok\",\"usage\":{{\"total_tokens\":42}}}}\r\n\
exit /b 0\r\n",
                log = call_log.display(),
                usage = usage_file.display(),
                ping_pwd = ping_pwd.display(),
            );
            fs::write(&path, script).unwrap();
            path
        };

        let cfg = format!(
            r#"{{
  "agy_bin": {},
  "pools": [],
  "prompt": "Reply with only: ok",
  "safety_buffer_secs": 15,
  "post_ping_sync_delay_secs": 1,
  "min_usage_fetch_interval_secs": 86400,
  "min_ping_interval_secs": 21600,
  "command_timeout_secs": 30
}}"#,
            json_string_literal(&mock_agy.display().to_string())
        );
        fs::write(&config_path, cfg).unwrap();

        Self {
            root,
            call_log,
            config_path,
            state_dir,
        }
    }

    fn read_calls(&self) -> Vec<String> {
        fs::read_to_string(&self.call_log)
            .unwrap_or_default()
            .lines()
            .map(|s| s.trim().to_string())
            .collect()
    }
}

impl Drop for TestSandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run_bin(args: &[&str], env_home: Option<&Path>) -> std::process::Output {
    let mut cmd = Command::new(bin_path());
    cmd.args(args);
    cmd.env_remove("GEMINI_API_KEY");
    if let Some(h) = env_home {
        cmd.env("HOME", h);
        #[cfg(windows)]
        {
            cmd.env("USERPROFILE", h);
            cmd.env("APPDATA", h.join("AppData").join("Roaming"));
            cmd.env("LOCALAPPDATA", h.join("AppData").join("Local"));
        }
    }
    cmd.output().expect("execute binary")
}

#[test]
fn end_to_end_cold_start_no_timer_pings_and_subsequent_check_makes_zero_calls() {
    let usage = r#"{
  "quota": {
    "gemini-weekly": {
      "remaining_fraction": 1.0,
      "reset_time": null,
      "reset_in_seconds": 0
    }
  }
}"#;
    let sb = TestSandbox::new("cold_no_timer", usage);

    let out1 = run_bin(
        &[
            "--config",
            sb.config_path.to_str().unwrap(),
            "--state-dir",
            sb.state_dir.to_str().unwrap(),
            "once",
        ],
        Some(&sb.root),
    );
    assert!(
        out1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );

    let calls1 = sb.read_calls();
    assert_eq!(
        calls1.iter().filter(|l| l.starts_with("usage ")).count(),
        1,
        "must call agy usage once on cold start: {:?}",
        calls1
    );
    assert_eq!(
        calls1.iter().filter(|l| l.starts_with("-p ")).count(),
        1,
        "must fire minimal ping once when no timer active: {:?}",
        calls1
    );
    let ping_line = calls1.iter().find(|l| l.starts_with("-p ")).unwrap();
    assert!(ping_line.contains("--model gemini-4-hydrogen-low"));
    assert!(ping_line.contains("--disable-slash-commands"));
    assert!(ping_line.contains("useG1Credits"));
    let ping_cwd = fs::read_to_string(sb.root.join("ping_pwd.txt")).expect("ping_pwd recorded");
    assert!(
        ping_cwd.trim().ends_with("ping-workdir"),
        "expected isolated ping-workdir, got: {}",
        ping_cwd.trim()
    );
    let log_text = fs::read_to_string(sb.state_dir.join("firstping.log")).expect("default log file");
    assert!(!log_text.trim().is_empty());

    // Clear call log and run `once` + `status --json` immediately after:
    // Both must make ZERO server/agy calls!
    fs::write(&sb.call_log, "").unwrap();
    let out2 = run_bin(
        &[
            "--config",
            sb.config_path.to_str().unwrap(),
            "--state-dir",
            sb.state_dir.to_str().unwrap(),
            "once",
        ],
        Some(&sb.root),
    );
    assert!(out2.status.success());

    let st_out = run_bin(
        &[
            "--config",
            sb.config_path.to_str().unwrap(),
            "--state-dir",
            sb.state_dir.to_str().unwrap(),
            "status",
            "--json",
        ],
        Some(&sb.root),
    );
    assert!(st_out.status.success());
    let parsed = parse_json(&String::from_utf8_lossy(&st_out.stdout)).expect("valid status json");
    assert_eq!(
        parsed
            .get("state")
            .and_then(|s| s.get("needs_usage_sync"))
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert!(parsed
        .get("log_path")
        .and_then(JsonValue::as_str)
        .map(|s| !s.is_empty())
        .unwrap_or(false));
    assert!(parsed
        .get("last_usage_fetch_utc")
        .and_then(JsonValue::as_str)
        .is_some());
    assert!(parsed
        .get("next_wakeup_utc")
        .and_then(JsonValue::as_str)
        .is_some());
    assert!(parsed
        .get("pools")
        .and_then(|p| p.get("gemini"))
        .and_then(|g| g.get("end_time_utc"))
        .and_then(JsonValue::as_str)
        .is_some());
    assert_eq!(sb.read_calls().len(), 0, "must make 0 agy calls while pending");
}

#[test]
fn doctor_config_service_print_and_lock_contention_work() {
    let usage = r#"{
  "quota": {
    "gemini-weekly": {
      "remaining_fraction": 0.90,
      "reset_time": "2030-01-01T00:00:00Z",
      "reset_in_seconds": 600000
    }
  }
}"#;
    let sb = TestSandbox::new("doctor_cfg", usage);

    let doc_out = run_bin(
        &[
            "--config",
            sb.config_path.to_str().unwrap(),
            "--state-dir",
            sb.state_dir.to_str().unwrap(),
            "doctor",
            "--dump-usage",
        ],
        Some(&sb.root),
    );
    assert!(
        doc_out.status.success(),
        "doctor stdout={} stderr={}",
        String::from_utf8_lossy(&doc_out.stdout),
        String::from_utf8_lossy(&doc_out.stderr)
    );
    let doc_stdout = String::from_utf8_lossy(&doc_out.stdout);
    assert!(doc_stdout.contains("[OK] agy CLI"));
    assert!(doc_stdout.contains("gemini-4-hydrogen-low"));

    // config init into a fresh path
    let new_cfg = sb.root.join("new_cfg.json");
    let cfg_out = run_bin(
        &["--config", new_cfg.to_str().unwrap(), "config", "init"],
        Some(&sb.root),
    );
    assert!(cfg_out.status.success());
    assert!(new_cfg.exists());

    // service print outputs systemd unit (Linux) or launchd plist (macOS)
    let svc_out = run_bin(
        &[
            "--config",
            sb.config_path.to_str().unwrap(),
            "--state-dir",
            sb.state_dir.to_str().unwrap(),
            "service",
            "print",
        ],
        Some(&sb.root),
    );
    assert!(svc_out.status.success());
    let svc_text = String::from_utf8_lossy(&svc_out.stdout);
    #[cfg(target_os = "linux")]
    {
        assert!(svc_text.contains("Restart=on-failure"));
        assert!(svc_text.contains("WantedBy=default.target"));
        assert!(!svc_text.contains("MemoryHigh=16M"));
        assert!(!svc_text.contains("CPUQuota=5%"));
        assert!(svc_text.contains("Environment=\"PATH="));
        assert!(svc_text.contains(".local/bin"));
    }
    #[cfg(target_os = "macos")]
    {
        assert!(svc_text.contains("io.github.raydenhui.antigravity-firstping"));
        assert!(svc_text.contains("<key>ProgramArguments</key>"));
        assert!(svc_text.contains("<key>RunAtLoad</key>"));
        assert!(svc_text.contains("<key>KeepAlive</key>"));
        assert!(svc_text.contains("<key>SuccessfulExit</key>"));
        assert!(svc_text.contains("<false/>"));
        assert!(svc_text.contains("/opt/homebrew/bin"));
        assert!(svc_text.contains(".local/bin"));
    }
    #[cfg(target_os = "windows")]
    {
        assert!(svc_text.contains("<Task version=\"1.2\""));
        assert!(svc_text.contains("<LogonTrigger>"));
        assert!(svc_text.contains("<RunLevel>LeastPrivilege</RunLevel>"));
        assert!(svc_text.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
    }

    // service print --cron outputs crontab line
    let cron_out = run_bin(
        &[
            "--config",
            sb.config_path.to_str().unwrap(),
            "--state-dir",
            sb.state_dir.to_str().unwrap(),
            "service",
            "print",
            "--cron",
        ],
        Some(&sb.root),
    );
    assert!(cron_out.status.success());
    let cron_text = String::from_utf8_lossy(&cron_out.stdout);
    assert!(cron_text.starts_with("*/5 * * * * PATH="));
    assert!(cron_text.contains("once >/dev/null 2>&1 # antigravity-firstping"));

    let cron_15 = run_bin(
        &[
            "--config",
            sb.config_path.to_str().unwrap(),
            "--state-dir",
            sb.state_dir.to_str().unwrap(),
            "service",
            "print",
            "--cron",
            "--every",
            "15",
        ],
        Some(&sb.root),
    );
    assert!(cron_15.status.success());
    assert!(String::from_utf8_lossy(&cron_15.stdout).starts_with("*/15 * * * * PATH="));

    let bad_every = run_bin(
        &["service", "print", "--every", "15"],
        Some(&sb.root),
    );
    assert!(!bad_every.status.success());

    // Lock contention: hold run.lock and ensure `run` rejects second instance
    let lock_path = sb.state_dir.join("run.lock");
    let _held = ProcessLock::acquire(&lock_path).unwrap();
    let run_out = run_bin(
        &[
            "--config",
            sb.config_path.to_str().unwrap(),
            "--state-dir",
            sb.state_dir.to_str().unwrap(),
            "run",
        ],
        Some(&sb.root),
    );
    assert!(!run_out.status.success());
    let err_text = String::from_utf8_lossy(&run_out.stderr);
    assert!(err_text.contains("already holding"));
}

#[test]
fn doctor_json_reports_ready_login_missing_agy_and_byok_exit_codes() {
    let usage = r#"{
  "quota": {
    "gemini-weekly": {
      "remaining_fraction": 0.90,
      "reset_time": "2030-01-01T00:00:00Z",
      "reset_in_seconds": 600000
    }
  }
}"#;
    let sb = TestSandbox::new("doctor_json", usage);

    // 1. Ready path (exit 0)
    let out_ready = run_bin(
        &[
            "--config",
            sb.config_path.to_str().unwrap(),
            "--state-dir",
            sb.state_dir.to_str().unwrap(),
            "doctor",
            "--json",
            "--dump-usage",
        ],
        Some(&sb.root),
    );
    assert_eq!(out_ready.status.code(), Some(0));
    let j_ready = parse_json(&String::from_utf8_lossy(&out_ready.stdout)).expect("doctor ready json");
    assert_eq!(j_ready.get("ready").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(
        j_ready
            .get("human_interaction_required")
            .and_then(JsonValue::as_bool),
        Some(false)
    );
    assert_eq!(j_ready.get("exit_code").and_then(JsonValue::as_i64), Some(0));
    assert!(j_ready
        .get("checks")
        .and_then(|c| c.get("usage"))
        .and_then(|u| u.get("raw"))
        .and_then(JsonValue::as_str)
        .is_some());
    let auth_detail = j_ready
        .get("checks")
        .and_then(|c| c.get("auth"))
        .and_then(|a| a.get("detail"))
        .and_then(JsonValue::as_str)
        .unwrap_or("");
    assert!(auth_detail.contains("Logged in as test@gmail.com"));
    assert!(!auth_detail.contains("falling back to file"));

    // 2. Unauthenticated path (exit 2, next_action = human_login)
    #[cfg(unix)]
    let mock_unauth = {
        let p = sb.root.join("mock_unauth.sh");
        fs::write(
            &p,
            "#!/bin/sh\ncase \"${1:-}\" in\n  --version) echo \"agy 1.5.24\"; exit 0 ;;\n  login) echo \"not logged in\"; exit 1 ;;\n  *) exit 1 ;;\nesac\n",
        )
        .unwrap();
        fs::set_permissions(&p, PermissionsExt::from_mode(0o755)).unwrap();
        p
    };
    #[cfg(windows)]
    let mock_unauth = {
        let p = sb.root.join("mock_unauth.cmd");
        fs::write(
            &p,
            "@echo off\r\nif \"%~1\"==\"--version\" (\r\n  echo agy 1.5.24\r\n  exit /b 0\r\n)\r\nif \"%~1\"==\"login\" (\r\n  echo not logged in\r\n  exit /b 1\r\n)\r\nexit /b 1\r\n",
        )
        .unwrap();
        p
    };
    let cfg_unauth = sb.root.join("cfg_unauth.json");
    fs::write(
        &cfg_unauth,
        format!(
            "{{\"agy_bin\":{}}}",
            json_string_literal(&mock_unauth.display().to_string())
        ),
    )
    .unwrap();
    let out_unauth = run_bin(
        &[
            "--config",
            cfg_unauth.to_str().unwrap(),
            "--state-dir",
            sb.state_dir.to_str().unwrap(),
            "doctor",
            "--json",
        ],
        Some(&sb.root),
    );
    assert_eq!(out_unauth.status.code(), Some(2));
    let j_unauth =
        parse_json(&String::from_utf8_lossy(&out_unauth.stdout)).expect("doctor unauth json");
    assert_eq!(
        j_unauth.get("next_action").and_then(JsonValue::as_str),
        Some("human_login")
    );
    assert_eq!(
        j_unauth
            .get("human_interaction_required")
            .and_then(JsonValue::as_bool),
        Some(true)
    );
    assert!(j_unauth.get("human_hint").and_then(JsonValue::as_str).is_some());

    // 3. Missing agy binary (exit 3, next_action = install_agy)
    let cfg_missing = sb.root.join("cfg_missing.json");
    fs::write(
        &cfg_missing,
        format!(
            "{{\"agy_bin\":{}}}",
            json_string_literal(&sb.root.join("nonexistent-agy-bin").display().to_string())
        ),
    )
    .unwrap();
    let out_missing = run_bin(
        &[
            "--config",
            cfg_missing.to_str().unwrap(),
            "--state-dir",
            sb.state_dir.to_str().unwrap(),
            "doctor",
            "--json",
        ],
        Some(&sb.root),
    );
    assert_eq!(out_missing.status.code(), Some(3));
    let j_missing =
        parse_json(&String::from_utf8_lossy(&out_missing.stdout)).expect("doctor missing json");
    assert_eq!(
        j_missing.get("next_action").and_then(JsonValue::as_str),
        Some("install_agy")
    );

    // 4. BYOK modelProvider conflict (exit 4, next_action = remove_byok)
    let agy_cfg_dir = sb.root.join(".gemini").join("antigravity-cli");
    fs::create_dir_all(&agy_cfg_dir).unwrap();
    fs::write(
        agy_cfg_dir.join("settings.json"),
        r#"{"modelProvider":"gemini"}"#,
    )
    .unwrap();
    let out_byok = run_bin(
        &[
            "--config",
            sb.config_path.to_str().unwrap(),
            "--state-dir",
            sb.state_dir.to_str().unwrap(),
            "doctor",
            "--json",
        ],
        Some(&sb.root),
    );
    assert_eq!(out_byok.status.code(), Some(4));
    let j_byok = parse_json(&String::from_utf8_lossy(&out_byok.stdout)).expect("doctor byok json");
    assert_eq!(
        j_byok.get("next_action").and_then(JsonValue::as_str),
        Some("remove_byok")
    );
}

#[test]
fn once_json_and_service_status_json_emit_valid_schemas() {
    let usage = r#"{
  "quota": {
    "gemini-weekly": {
      "remaining_fraction": 1.0,
      "reset_time": null,
      "reset_in_seconds": 0
    }
  }
}"#;
    let sb = TestSandbox::new("once_svc_json", usage);

    let dry_out = run_bin(
        &[
            "--config",
            sb.config_path.to_str().unwrap(),
            "--state-dir",
            sb.state_dir.to_str().unwrap(),
            "once",
            "--dry-run",
            "--json",
        ],
        Some(&sb.root),
    );
    assert!(dry_out.status.success());
    let j_dry = parse_json(&String::from_utf8_lossy(&dry_out.stdout)).expect("once dry json");
    assert_eq!(j_dry.get("dry_run").and_then(JsonValue::as_bool), Some(true));
    assert_eq!(
        j_dry.get("usage_fetches").and_then(JsonValue::as_i64),
        Some(1)
    );
    assert_eq!(j_dry.get("pings_sent").and_then(JsonValue::as_i64), Some(0));
    assert!(
        !sb.state_dir.join("firstping.log").exists(),
        "dry-run must not create firstping.log"
    );

    let live_out = run_bin(
        &[
            "--config",
            sb.config_path.to_str().unwrap(),
            "--state-dir",
            sb.state_dir.to_str().unwrap(),
            "once",
            "--json",
        ],
        Some(&sb.root),
    );
    assert!(live_out.status.success());
    let j_live = parse_json(&String::from_utf8_lossy(&live_out.stdout)).expect("once live json");
    assert_eq!(
        j_live.get("dry_run").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert_eq!(j_live.get("pings_sent").and_then(JsonValue::as_i64), Some(1));
    assert!(j_live
        .get("next_wakeup_utc")
        .and_then(JsonValue::as_str)
        .is_some());

    let svc_out = run_bin(
        &[
            "--config",
            sb.config_path.to_str().unwrap(),
            "--state-dir",
            sb.state_dir.to_str().unwrap(),
            "service",
            "status",
            "--json",
        ],
        Some(&sb.root),
    );
    assert!(svc_out.status.success());
    let j_svc =
        parse_json(&String::from_utf8_lossy(&svc_out.stdout)).expect("service status json");
    assert_eq!(
        j_svc.get("supported").and_then(JsonValue::as_bool),
        Some(true)
    );
    assert_eq!(
        j_svc.get("installed").and_then(JsonValue::as_bool),
        Some(false)
    );
    let unit_path = j_svc
        .get("unit_path")
        .and_then(JsonValue::as_str)
        .expect("unit_path string");
    #[cfg(target_os = "linux")]
    {
        assert_eq!(
            j_svc.get("manager").and_then(JsonValue::as_str),
            Some("systemd")
        );
        assert!(unit_path.ends_with(".service"));
    }
    #[cfg(target_os = "macos")]
    {
        assert_eq!(
            j_svc.get("manager").and_then(JsonValue::as_str),
            Some("launchd")
        );
        assert!(unit_path.ends_with(".plist"));
    }
    #[cfg(target_os = "windows")]
    {
        assert_eq!(
            j_svc.get("manager").and_then(JsonValue::as_str),
            Some("task_scheduler")
        );
        assert!(unit_path.ends_with(".xml"));
    }
}
