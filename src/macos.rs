//! Native helper protocol: inputs over private pipes, never in argv.
use crate::{
    capture::{DisplayOutput, RawFrame},
    guard::AbortSignal,
    types::*,
};
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, Command, Stdio},
    time::Duration,
};

pub fn start(op: &str, data: Value) -> Result<Child> {
    let path = std::env::current_exe()?.with_file_name("aerodive-native");
    let mut child = Command::new(path)
        .arg(op)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("missing aerodive-native, run scripts/build-macos.sh")?;
    writeln!(child.stdin.as_mut().unwrap(), "{data}")?;
    Ok(child)
}
pub fn call<T: serde::de::DeserializeOwned>(op: &str, data: Value) -> Result<T> {
    let output = start(op, data)?.wait_with_output()?;
    ensure!(
        output.status.success(),
        "macOS {op} failed. Check Accessibility and Screen Recording permissions."
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}
pub fn input(data: Value, abort: &AbortSignal) -> Result<()> {
    ensure!(!abort.is_aborted(), "Cancelled");
    let mut child = start("input", data)?;
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(
                status.success() && !abort.is_aborted(),
                "Input interrupted or unsupported"
            );
            return Ok(());
        }
        if abort.is_aborted() {
            let _ = child.stdin.take();
            let _ = child.wait();
            anyhow::bail!("Cancelled")
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}
pub fn events(op: &'static str, data: Value, handler: impl Fn(String) + Send + 'static) {
    std::thread::spawn(move || {
        if let Ok(mut child) = start(op, data) {
            for line in BufReader::new(child.stdout.take().unwrap())
                .lines()
                .map_while(Result::ok)
            {
                if let Ok(s) = serde_json::from_str::<String>(&line) {
                    handler(s)
                }
            }
            let _ = child.wait();
        }
        handler("exit".to_string());
    });
}
pub fn displays() -> Vec<DisplayOutput> {
    call::<Vec<Rect>>("displays", json!({}))
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(i, rect)| DisplayOutput {
            rect,
            adapter_index: 0,
            output_index: i as u32,
        })
        .collect()
}
#[cfg(test)]
pub fn capture(_: Option<(i32, i32)>) -> Result<RawFrame> {
    // Unit tests run without a WindowServer. Native captures are checked by smoke-macos.py.
    Ok(RawFrame {
        rect: Rect::new(0, 0, 640, 480),
        image: image::RgbImage::new(640, 480).into(),
        dirty_rects: 1,
        elapsed_ms: 0,
        backend: "test".into(),
    })
}
#[cfg(not(test))]
pub fn capture(point: Option<(i32, i32)>) -> Result<RawFrame> {
    let now = std::time::Instant::now();
    let (rect, bytes): (Rect, String) = call("capture", json!({"point":point}))?;
    let rgb = image::load_from_memory(&STANDARD.decode(bytes)?)?.to_rgb8();
    ensure!(
        rgb.dimensions() == (rect.width as u32, rect.height as u32),
        "Screen coordinate mismatch"
    );
    Ok(RawFrame {
        rect,
        image: rgb.into(),
        dirty_rects: 1,
        elapsed_ms: now.elapsed().as_millis() as u64,
        backend: "ScreenCaptureKit".into(),
    })
}
pub fn ocr(
    rgb: &image::RgbImage,
    rect: Rect,
    roi: Rect,
    max: usize,
    id: u32,
    lang: &str,
) -> Result<Vec<UiElement>> {
    let jpeg = crate::capture::encode_jpeg(rgb, 95)?;
    call(
        "ocr",
        json!({"image":STANDARD.encode(jpeg),"rect":rect,"roi":roi,"max":max,"id":id,"lang":lang}),
    )
}

use std::sync::{Arc, Mutex};
pub struct Recording(Child);
impl Drop for Recording {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
type Audio = Arc<Mutex<Vec<f32>>>;
pub fn microphone() -> Result<(u32, Audio, Recording)> {
    use std::io::Read;
    let mut child = Recording(start("mic", json!({}))?);
    let mut pipe = child.0.stdout.take().unwrap();
    let mut rate = [0; 4];
    pipe.read_exact(&mut rate)?;
    let output = Audio::default();
    let samples = output.clone();
    std::thread::spawn(move || {
        let mut frame = [0; 1024];
        while pipe.read_exact(&mut frame).is_ok() {
            samples.lock().unwrap().extend(
                frame
                    .chunks_exact(4)
                    .map(|s| f32::from_le_bytes(s.try_into().unwrap())),
            );
        }
    });
    Ok((u32::from_le_bytes(rate), output, child))
}

pub fn overlay(data: Value) {
    static PANEL: Mutex<Option<Child>> = Mutex::new(None);
    let mut panel = PANEL.lock().unwrap();
    if panel.is_none() {
        *panel = start("overlay", data).ok();
    } else if let Some(p) = panel.as_mut() {
        if writeln!(p.stdin.as_mut().unwrap(), "{data}").is_err() {
            let _ = p.wait();
            *panel = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{providers::prompt::build_system_prompt, tier0, types::*};
    #[test]
    fn mac_shortcuts_and_launch() {
        let copy = tier0::try_match_fast_lane("copy").unwrap();
        assert!(matches!(&copy.actions[0],Action::Hotkey{keys} if keys==&["cmd","c"]));
        let editor = tier0::try_match_fast_lane("open textedit").unwrap();
        assert!(matches!(&editor.actions[0],Action::Launch{target,..} if target=="TextEdit"));
        assert!(tier0::launch_target("TextEdit", &["argument".into()]).is_err());
        assert!(tier0::launch_target("unknown", &[]).is_err());
    }
    #[test]
    fn mac_prompt_preserves_custom_instructions() {
        let rules = "Windows ctrl PowerShell";
        let prompt = build_system_prompt(RunMode::Drive, true, false, 2, rules);
        assert!(prompt.contains(rules) && prompt.contains("macOS") && prompt.contains("zsh"));
    }
}
