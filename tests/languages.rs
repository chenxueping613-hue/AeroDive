use aerodive::{
    config::AppConfig,
    guard::{match_high_risk_label, AbortSignal},
    tier0::{execute_tier0_with_mode, try_match_fast_lane},
    types::RunMode,
};
use std::process::Command;

#[test]
fn five_cli_locales_and_precedence() {
    for (lang, label) in [
        ("zh-CN", "启动常驻指挥条"),
        ("zh-Hant", "啟動常駐指令列"),
        ("en", "Start the command bar"),
        ("ja-JP", "コマンドバーを起動"),
        ("ko", "명령 모음 시작"),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_aerodive"))
            .env("AERODIVE_LANG", "zh-TW")
            .args(["--lang", lang, "--help"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let help = String::from_utf8(out.stdout).unwrap();
        assert!(help.contains(label), "{lang}: {help}");
        assert!(help.contains("--lang") && help.contains("launch-browser"));
    }
}
#[test]
fn env_and_invalid_cli_language() {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aerodive"));
    let help = command
        .env("AERODIVE_LANG", "ja")
        .arg("--help")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&help.stdout).contains("コマンドバーを起動"));
    let out = Command::new(env!("CARGO_BIN_EXE_aerodive"))
        .args(["--lang=unknown", "--help"])
        .output()
        .unwrap();
    assert!(!out.status.success());
}
#[test]
fn legacy_settings_and_explicit_language_are_preserved() {
    let old: AppConfig =
        toml::from_str("[voice]\nlanguage='zh'\n[capture]\nocr_lang='en-US'").unwrap();
    assert_eq!(old.general.language, "auto");
    assert_eq!(old.voice.language, "zh");
    assert_eq!(old.capture.ocr_lang, "en-US");
    let template: AppConfig = toml::from_str(include_str!("../aerodive.example.toml")).unwrap();
    assert_eq!(template.general.language, "auto");
    assert_eq!(template.voice.language, "auto");
    assert!(!template.general.allow_shell);
    assert_eq!(template.general.mode, RunMode::Approve);
}
#[test]
fn shortcuts_are_equivalent_and_guarded() {
    for set in [
        ["复制", "複製", "copy", "コピー", "복사"],
        ["粘贴", "貼上", "paste", "貼り付け", "붙여넣기"],
        [
            "打开计算器",
            "開啟計算機",
            "open calculator",
            "電卓を開く",
            "계산기 열기",
        ],
    ] {
        let expected = serde_json::to_value(try_match_fast_lane(set[0]).unwrap().actions).unwrap();
        for text in set {
            let cmd = try_match_fast_lane(text).unwrap();
            assert_eq!(serde_json::to_value(&cmd.actions).unwrap(), expected);
            for mode in [RunMode::Guide, RunMode::Background] {
                assert!(execute_tier0_with_mode(&cmd, mode, &AbortSignal::new()).is_err());
            }
        }
    }
    for text in [
        "複製然後貼上",
        "コピーしてから貼り付け",
        "복사 그리고 붙여넣기",
    ] {
        assert!(try_match_fast_lane(text).is_none());
    }
}
#[test]
fn sensitive_buttons_remain_high_risk_regardless_of_ui_language() {
    for label in [
        "确认支付",
        "確認轉帳",
        "submit order",
        "注文を確定",
        "지금 결제",
    ] {
        assert!(match_high_risk_label(label).is_some(), "{label}");
    }
}

#[test]
fn mcp_steering_ack_keeps_legacy_text_and_user_input() {
    use std::{io::Write, process::Stdio};
    // No desktop actions. The control request only adds to this process's queue.
    for (tag, prefix) in [
        ("zh-CN", "已实时注入纠偏指令: "),
        ("zh-TW", "已更新指令："),
        ("en", "Updated instruction: "),
        ("ja", "指示を更新："),
        ("ko", "지시 변경: "),
    ] {
        let mut process = Command::new(env!("CARGO_BIN_EXE_aerodive"))
            .args(["--lang", tag, "--no-overlay", "--mode", "guide", "mcp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let instruction = "한글 / 保存 / {}";
        let call = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"desktop_steer","arguments":{"instruction":instruction}}});
        writeln!(process.stdin.take().unwrap(), "{call}").unwrap();
        let output = process.wait_with_output().unwrap();
        assert!(output.status.success(), "{:?}", output.stderr);
        let response: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(
            response["result"]["content"][0]["text"],
            format!("{prefix}{instruction}")
        );
        assert_eq!(response["result"]["isError"], false);
    }
}
