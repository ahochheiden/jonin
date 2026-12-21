use std::fs;
use std::process::Command;

#[test]
fn events_json_emits_ndjson_with_split_stdout_and_stderr() {
    let dir = std::env::temp_dir().join(format!("jonin-events-json-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");

    let emit_cmd = if cfg!(windows) {
        "echo hello_out&& echo warn_err 1>&2&& echo ok > $out"
    } else {
        "printf 'hello_out\\n' && printf 'warn_err\\n' >&2 && printf 'ok' > $out"
    };
    let fail_cmd = if cfg!(windows) {
        "echo boom_err 1>&2&& exit /b 2"
    } else {
        "printf 'boom_err\\n' >&2 && exit 2"
    };
    let manifest = format!(
        "rule emit\n  command = {emit_cmd}\n  description = EMIT $out\n  pool = console\nrule fail\n  command = {fail_cmd}\n  description = FAIL $out\nbuild a.out: emit\nbuild bad.out: fail\ndefault a.out\n"
    );
    fs::write(dir.join("build.ninja"), manifest).expect("write manifest");

    let bin = env!("CARGO_BIN_EXE_jonin");

    // 1. Passing build (including pool = console) emits valid NDJSON with split stdout/stderr.
    let out1 = Command::new(bin)
        .args([
            "-C",
            dir.to_str().expect("utf8"),
            "--watchman=off",
            "--events=json",
        ])
        .output()
        .expect("run jonin pass");
    assert!(
        out1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let stdout1 = String::from_utf8(out1.stdout).expect("utf8 stdout");
    let lines1: Vec<&str> = stdout1.lines().collect();
    assert_eq!(
        lines1.len(),
        4,
        "expected plan, start, finish, done: {stdout1}"
    );
    assert!(lines1[0].starts_with(r#"{"event":"plan","total":1,"wanted":1}"#));
    assert!(lines1[1].contains(r#""event":"start""#));
    assert!(lines1[1].contains(r#""desc":"EMIT a.out""#));
    assert!(lines1[1].contains(r#""outputs":["a.out"]"#));
    assert!(lines1[2].contains(r#""event":"finish""#));
    assert!(lines1[2].contains(r#""exit_code":0"#));
    assert!(lines1[2].contains(r#""stdout":"hello_out"#));
    assert!(lines1[2].contains(r#""stderr":"warn_err"#));
    assert!(!lines1[2].contains(r#""command":"#));
    assert!(lines1[3].contains(r#""event":"done","edges_run":1,"failures":0"#));

    // 2. Null rebuild emits only plan(total=0) and done(edges_run=0).
    let out2 = Command::new(bin)
        .args([
            "-C",
            dir.to_str().expect("utf8"),
            "--watchman=off",
            "--events=json",
        ])
        .output()
        .expect("run jonin null");
    assert!(out2.status.success());
    let stdout2 = String::from_utf8(out2.stdout).expect("utf8 stdout");
    let lines2: Vec<&str> = stdout2.lines().collect();
    assert_eq!(lines2.len(), 2, "expected plan and done: {stdout2}");
    assert_eq!(lines2[0], r#"{"event":"plan","total":0,"wanted":1}"#);
    assert_eq!(
        lines2[1],
        r#"{"event":"done","edges_run":0,"failures":0,"elapsed_ms":0}"#
    );

    // 3. Failing edge emits command, non-zero exit_code, stderr, and exits non-zero.
    let out3 = Command::new(bin)
        .args([
            "-C",
            dir.to_str().expect("utf8"),
            "--watchman=off",
            "--events=json",
            "bad.out",
        ])
        .output()
        .expect("run jonin fail");
    assert!(!out3.status.success());
    let stdout3 = String::from_utf8(out3.stdout).expect("utf8 stdout");
    let lines3: Vec<&str> = stdout3.lines().collect();
    assert_eq!(
        lines3.len(),
        4,
        "expected plan, start, finish, done: {stdout3}"
    );
    assert!(lines3[2].contains(r#""exit_code":2"#));
    assert!(lines3[2].contains(r#""command":"#));
    assert!(lines3[2].contains(r#""stderr":"boom_err"#));
    assert!(lines3[3].contains(r#""event":"done","edges_run":1,"failures":1"#));

    // 4. Invalid --events value fails cleanly.
    let out4 = Command::new(bin)
        .args(["--events=bogus"])
        .output()
        .expect("run jonin bad events");
    assert!(!out4.status.success());
    assert!(String::from_utf8_lossy(&out4.stderr).contains("invalid --events format 'bogus'"));

    let _ = fs::remove_dir_all(&dir);
}
