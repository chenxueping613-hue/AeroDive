use crate::capture::{list_display_outputs, ScreenCapturer};
use crate::config::AppConfig;
use crate::dpi;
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
    println!("       AeroDive v{} 环境一键全项体检报告", env!("CARGO_PKG_VERSION"));
    println!("================================================\n");

    // 1. DPI 与多显示器布局
    let geom = dpi::get_screen_geometry();
    let displays = list_display_outputs();
    println!(
        "[OK]   虚拟桌面与 DPI : {}x{} @ ({},{}) | 主屏 {}x{} | DPI={} | 检测到 {} 块显示器",
        geom.virtual_rect.width,
        geom.virtual_rect.height,
        geom.virtual_rect.x,
        geom.virtual_rect.y,
        geom.primary_rect.width,
        geom.primary_rect.height,
        geom.dpi_x,
        displays.len()
    );
    for (idx, d) in displays.iter().enumerate() {
        println!(
            "         └─ 显示器 #{idx} (GPU#{}, Out#{}): {}x{} @ ({},{})",
            d.adapter_index, d.output_index, d.rect.width, d.rect.height, d.rect.x, d.rect.y
        );
    }

    // 2. DXGI / GDI 抓屏实测
    let mut cap = ScreenCapturer::new(cfg.capture.prefer_dxgi);
    match cap.capture_raw() {
        Ok(frame) => {
            println!(
                "[OK]   抓屏引擎测试   : backend={} | {}x{} | 耗时 {} ms",
                frame.backend,
                frame.image.width(),
                frame.image.height(),
                frame.elapsed_ms
            );
        }
        Err(err) => {
            println!("[FAIL] 抓屏引擎测试   : {err}");
        }
    }

    // 3. 进程权限与 UIPI 状态
    #[cfg(windows)]
    {
    let elevated = uia::is_current_process_elevated();
    if elevated {
        println!("[OK]   进程权限/UIPI  : 当前为管理员权限（可操作提权窗口，注意控制风险）");
    } else {
        println!("[OK]   进程权限/UIPI  : 当前为标准用户权限（遇到管理员提权窗口将自动触发 UIPI 保护提示，不会死循环）");
    }

    }
    // 4. WinRT 原生离线中文 OCR
    let langs = ocr::list_available_ocr_languages();
    if langs.is_empty() {
        println!("[WARN] 系统离线 OCR : 未检测到系统可用的 OCR 语言包");
    } else {
        let has_zh = langs.iter().any(|l| l.to_lowercase().contains("zh"));
        let tag = if has_zh { "[OK]  " } else { "[WARN]" };
        println!(
            "{tag} 系统离线 OCR : 已就绪 ({} 个语言包: {}) | 当前模式={}",
            langs.len(),
            langs.join(", "),
            cfg.capture.ocr_mode
        );
    }

    // 5. 麦克风 WASAPI 探测
    #[cfg(windows)]
    {
    let host = cpal::default_host();
    match host.default_input_device() {
        Some(dev) => {
            let name = dev.name().unwrap_or_else(|_| "默认麦克风".into());
            let fmt = dev
                .default_input_config()
                .map(|c| format!("{}Hz {}ch", c.sample_rate().0, c.channels()))
                .unwrap_or_else(|_| "未知格式".into());
            println!("[OK]   麦克风输入设备 : {name} ({fmt}) | 语音模式={}", cfg.voice.mode);
        }
        None => {
            println!("[WARN] 麦克风输入设备 : 未检测到麦克风（不影响文字/MCP操控）");
        }
    }

    }
    #[cfg(target_os="macos")]
    println!("macOS permissions: {:?}",crate::macos::call::<serde_json::Value>("permissions",serde_json::json!({})));
    // 6. 全局唤醒热键冲突探测
    #[cfg(windows)]
    {
    let hk = &cfg.overlay.hotkey;
    match probe_hotkey_available(hk) {
        Ok(()) => println!("[OK]   全局唤醒热键   : {hk} 可用，未被其他软件抢占"),
        Err(err) => println!("[WARN] 全局唤醒热键   : {hk} 已被占用 ({err})，建议在 aerodive.toml 修改 overlay.hotkey"),
    }

    }
    // 7. 安全策略、隐私盾、自定义规则与预算熔断
    match cfg.validate_policy() {
        Ok(()) => println!("[OK]   模型合规策略   : 通过（已全面禁止 Claude / Anthropic 协议与模型）"),
        Err(err) => println!("[FAIL] 模型合规策略   : {err}"),
    }
    println!(
        "[OK]   隐私盾与防风控 : 已监控 {} 个敏感窗口关键字 | {} 个慢速节流软件 ({}ms) | 熔断上限 {}s / {}次API",
        cfg.safety.blocked_windows.len(),
        cfg.safety.slow_apps.len(),
        cfg.safety.slow_app_delay_ms,
        cfg.general.max_run_secs,
        cfg.general.max_api_calls_per_run
    );
    if let Some(Err((path, err))) = cfg.check_custom_instructions_file() {
        println!(
            "[WARN] 自定义持久规则 : 规则文件读取失败 ({}): {err}",
            path.display()
        );
    } else {
        let custom_len = cfg.resolved_custom_instructions().chars().count();
        if custom_len > 0 {
            println!("[OK]   自定义持久规则 : 已加载 ({custom_len} 字符)");
        } else {
            println!("[INFO] 自定义持久规则 : 未配置（可在 aerodive.toml 的 custom_instructions 中写入个人规矩）");
        }
    }

    // 8. 模型端点配置与本地服务连通性
    let has_key = cfg.planner.resolved_api_key().is_some();
    let is_local = cfg.planner.is_local_endpoint();
    if has_key || is_local {
        println!(
            "[OK]   主大脑配置     : {}:{} (备线 {} 条, base={})",
            cfg.planner.provider,
            cfg.planner.model,
            cfg.planner_fallback.len(),
            cfg.planner.resolved_base_url()
        );
    } else {
        println!(
            "[WARN] 主大脑配置     : {}:{} 尚未检测到 API Key（请写入 aerodive.toml 或设置对应环境变量）",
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
            println!("[OK]   本地 Ollama    : 在线 ({ping_url})");
        } else {
            println!("[WARN] 本地 Ollama    : 未连接 ({ping_url})，请先启动 `ollama serve`");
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
            println!("[OK]   浏览器 CDP     : 端口 {} 在线，可 0.2s 降维操控网页", cfg.general.cdp_port);
        } else {
            println!("[WARN] 浏览器 CDP     : 端口 {} 未监听（可运行 `aerodive launch-browser --port {}`）", cfg.general.cdp_port, cfg.general.cdp_port);
        }
    } else {
        println!("[INFO] 浏览器 CDP     : 当前按需关闭 (cdp_port=0)");
    }

    println!("\n体检结束。运行 `aerodive inspect` 可实测当前前景窗口感知，运行 `aerodive app` 启动常驻指挥条。");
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
