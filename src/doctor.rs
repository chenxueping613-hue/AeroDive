use crate::capture::{list_display_outputs, ScreenCapturer};
use crate::config::AppConfig;
use crate::dpi;
use crate::i18n as ui;
use crate::ocr;
#[cfg(windows)]
use crate::overlay::parse_hotkey_spec;
#[cfg(windows)]
use crate::uia;
#[cfg(windows)]
use cpal::traits::{DeviceTrait, HostTrait};
use std::time::Duration;

/// `aerodive doctor` 一键全项体检：1 秒排查所有 Windows 桌面 Agent 高频环境坑
pub async fn run_doctor(cfg: &AppConfig) {
    println!("================================================");
    println!(
        "AeroDive v{} · {} [{}]",
        env!("CARGO_PKG_VERSION"),
        ui::CHECK.get(),
        ui::current().tag()
    );
    println!("================================================\n");

    // 1. DPI 与多显示器布局
    let geom = dpi::get_screen_geometry();
    let displays = list_display_outputs();
    println!(
        "[OK] {}: {}x{} @ ({},{}) | {} {}x{} | DPI={} | {}: {}",
        ui::DESKTOP.get(),
        geom.virtual_rect.width,
        geom.virtual_rect.height,
        geom.virtual_rect.x,
        geom.virtual_rect.y,
        ui::PRIMARY.get(),
        geom.primary_rect.width,
        geom.primary_rect.height,
        geom.dpi_x,
        ui::SCREEN.get(),
        displays.len()
    );
    for (idx, d) in displays.iter().enumerate() {
        println!(
            "   └─ {} #{idx} (GPU#{}, Out#{}): {}x{} @ ({},{})",
            ui::SCREEN.get(),
            d.adapter_index,
            d.output_index,
            d.rect.width,
            d.rect.height,
            d.rect.x,
            d.rect.y
        );
    }

    // 2. DXGI / GDI 抓屏实测
    let mut cap = ScreenCapturer::new(cfg.capture.prefer_dxgi);
    match cap.capture_raw() {
        Ok(frame) => {
            println!(
                "[OK] {}: backend={} | {}x{} | {} ms",
                ui::CAPTURE.get(),
                frame.backend,
                frame.image.width(),
                frame.image.height(),
                frame.elapsed_ms
            );
        }
        Err(err) => {
            println!("[FAIL] {}: {err}", ui::CAPTURE.get());
        }
    }

    // 3. 进程权限与 UIPI 状态
    #[cfg(windows)]
    {
        let elevated = uia::is_current_process_elevated();
        if elevated {
            println!("[WARN] {}", ui::ADMIN.get());
        } else {
            println!("[OK] {}", ui::STANDARD.get());
        }
    }
    // 4. WinRT 原生离线中文 OCR
    let langs = ocr::list_available_ocr_languages();
    if langs.is_empty() {
        println!("[WARN] {}", ui::NO_OCR.get());
    } else {
        let has_zh = langs.iter().any(|l| l.to_lowercase().contains("zh"));
        let tag = if has_zh { "[OK]  " } else { "[WARN]" };
        println!(
            "{tag} OCR ({}): {} | {}={}",
            langs.len(),
            langs.join(", "),
            ui::MODE.get(),
            cfg.capture.ocr_mode
        );
    }

    // 5. 麦克风 WASAPI 探测
    #[cfg(windows)]
    {
        let host = cpal::default_host();
        match host.default_input_device() {
            Some(dev) => {
                let name = dev.name().unwrap_or_else(|_| ui::MIC.get().into());
                let fmt = dev
                    .default_input_config()
                    .map(|c| format!("{}Hz {}ch", c.sample_rate().0, c.channels()))
                    .unwrap_or_else(|_| "?".into());
                println!(
                    "[OK] {}: {name} ({fmt}) | {}={}",
                    ui::MIC.get(),
                    ui::VOICE.get(),
                    cfg.voice.mode
                );
            }
            None => {
                println!("[WARN] {}", ui::NO_MIC.get());
            }
        }
    }
    #[cfg(target_os = "macos")]
    println!(
        "macOS permissions: {:?}",
        crate::macos::call::<serde_json::Value>("permissions", serde_json::json!({}))
    );
    // 6. 全局唤醒热键冲突探测
    #[cfg(windows)]
    {
        let hk = &cfg.overlay.hotkey;
        match probe_hotkey_available(hk) {
            Ok(()) => println!("[OK] {}: {hk}", ui::KEY.get()),
            Err(err) => println!(
                "[WARN] {}: {hk} ({err}) · aerodive.toml → overlay.hotkey",
                ui::KEY.get()
            ),
        }
    }
    // 7. 安全策略、隐私盾、自定义规则与预算熔断
    match cfg.validate_policy() {
        Ok(()) => println!("[OK] {}", ui::POLICY.get()),
        Err(err) => println!("[FAIL] {}: {err}", ui::POLICY.get()),
    }
    println!(
        "[OK] {}: {} / {} ({}ms) / {}s / {} API",
        ui::LIMITS.get(),
        cfg.safety.blocked_windows.len(),
        cfg.safety.slow_apps.len(),
        cfg.safety.slow_app_delay_ms,
        cfg.general.max_run_secs,
        cfg.general.max_api_calls_per_run
    );
    if let Some(Err((path, err))) = cfg.check_custom_instructions_file() {
        println!("[WARN] {} ({}): {err}", ui::RULES.get(), path.display());
    } else {
        let custom_len = cfg.resolved_custom_instructions().chars().count();
        if custom_len > 0 {
            println!("[OK] {}: {custom_len}", ui::RULES.get());
        } else {
            println!(
                "[INFO] {}: — (aerodive.toml → custom_instructions)",
                ui::RULES.get()
            );
        }
    }

    // 8. 模型端点配置与本地服务连通性
    let has_key = cfg.planner.resolved_api_key().is_some();
    let is_local = cfg.planner.is_local_endpoint();
    if has_key || is_local {
        println!(
            "[OK] {}: {}:{} (fallback={}, base={})",
            ui::HELP_MODEL.get(),
            cfg.planner.provider,
            cfg.planner.model,
            cfg.planner_fallback.len(),
            cfg.planner.resolved_base_url()
        );
    } else {
        println!(
            "[WARN] {}: {}:{} (aerodive.toml)",
            ui::NO_KEY.get(),
            cfg.planner.provider,
            cfg.planner.model
        );
    }

    // 若配置了本地 Ollama 或本地 ASR，顺手 400ms 探测是否在线
    if cfg.planner.provider.eq_ignore_ascii_case("ollama") {
        let ping_url = format!("{}/api/tags", cfg.planner.resolved_base_url());
        let ok = crate::providers::shared_http_client()
            .get(&ping_url)
            .timeout(Duration::from_millis(450))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false);
        if ok {
            println!("[OK] Ollama ({ping_url})");
        } else {
            println!("[WARN] Ollama ({ping_url}) → ollama serve");
        }
    }

    if cfg.general.cdp_port > 0 {
        let cdp_url = format!("http://127.0.0.1:{}/json/version", cfg.general.cdp_port);
        let ok = crate::providers::shared_http_client()
            .get(&cdp_url)
            .timeout(Duration::from_millis(400))
            .send()
            .await
            .map(|r| r.status().is_success())
            .unwrap_or(false);
        if ok {
            println!("[OK] CDP :{}", cfg.general.cdp_port);
        } else {
            println!(
                "[WARN] CDP :{} → aerodive launch-browser --port {}",
                cfg.general.cdp_port, cfg.general.cdp_port
            );
        }
    } else {
        println!("[INFO] CDP: off (cdp_port=0)");
    }

    println!("{}: aerodive inspect · aerodive app", ui::NEXT.get());
}

#[cfg(windows)]
fn probe_hotkey_available(spec: &str) -> anyhow::Result<()> {
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
        };
        const TEST_ID: i32 = 0xAE77;
        let (mods, vk) = parse_hotkey_spec(spec);
        RegisterHotKey(None, TEST_ID, HOT_KEY_MODIFIERS(mods), vk)?;
        let _ = UnregisterHotKey(None, TEST_ID);
        Ok(())
    }

    #[cfg(not(windows))]
    {
        let _ = spec;
        Ok(())
    }
}
