use crate::i18n as ui;
use crate::types::{RunReport, StepRecord};
use anyhow::Result;
use base64::Engine;
use chrono::Local;
use std::path::{Path, PathBuf};

struct FrameMeta {
    step: usize,
    thought: String,
    actions_json: String,
    outcome: String,
    ms: u64,
    image_path: Option<PathBuf>,
}

/// 每次任务运行的轨迹记录器：截图即时落盘，内存仅保留路径引用（零内存堆积），结束时按需流式读取生成离线 replay.html
pub struct TraceRecorder {
    enabled: bool,
    run_dir: PathBuf,
    frames: Vec<FrameMeta>,
}

/// 回放目录最大保留历史条数（自动清理最老记录防常驻运行撑爆磁盘）
const MAX_SAVED_RUNS: usize = 30;

impl TraceRecorder {
    pub fn start(enabled: bool, runs_root: &Path, goal: &str) -> Self {
        let stamp = Local::now().format("%Y%m%d_%H%M%S").to_string();
        let short_id = &uuid::Uuid::new_v4().to_string()[..6];
        let run_dir = runs_root.join(format!("{stamp}_{short_id}"));
        if enabled {
            prune_old_runs(runs_root, MAX_SAVED_RUNS.saturating_sub(1));
            let _ = std::fs::create_dir_all(&run_dir);
            let _ = std::fs::write(run_dir.join("goal.txt"), goal);
        }
        Self {
            enabled,
            run_dir,
            frames: Vec::new(),
        }
    }

    pub fn record_step(&mut self, rec: &StepRecord, jpeg_bytes: Option<&[u8]>) {
        if !self.enabled {
            return;
        }
        let image_path = if let Some(bytes) = jpeg_bytes {
            let p = self.run_dir.join(format!("step_{:02}.jpg", rec.step));
            if std::fs::write(&p, bytes).is_ok() {
                Some(p)
            } else {
                None
            }
        } else {
            None
        };

        let actions_json = serde_json::to_string_pretty(&rec.actions).unwrap_or_default();
        self.frames.push(FrameMeta {
            step: rec.step,
            thought: rec.thought.clone(),
            actions_json,
            outcome: rec.outcome.clone(),
            ms: rec.latency_ms,
            image_path,
        });
    }

    /// 保留已写入的截图，只同步最后一帧被纠偏更正的动作与结果。
    pub(crate) fn revise_last_step(&mut self, rec: &StepRecord) {
        if let Some(frame) = self.frames.last_mut().filter(|f| f.step == rec.step) {
            frame.actions_json = serde_json::to_string_pretty(&rec.actions).unwrap_or_default();
            frame.outcome.clone_from(&rec.outcome);
        }
    }

    /// 结束任务：写出完整 report.json 与可双击离线观看的暗黑风电影级回放页 `replay.html`
    pub fn finalize(&self, report: &RunReport) -> Result<Option<PathBuf>> {
        if !self.enabled {
            return Ok(None);
        }
        let _ = std::fs::create_dir_all(&self.run_dir);
        let report_json = serde_json::to_string_pretty(report)?;
        std::fs::write(self.run_dir.join("report.json"), &report_json)?;

        let html = render_replay_html(report, &self.frames);
        let html_path = self.run_dir.join("replay.html");
        std::fs::write(&html_path, html)?;
        // replay.html 已内嵌全部帧的 base64 图像，安全清理临时 step_*.jpg 避免双份占盘
        for frame in &self.frames {
            if let Some(ref img_path) = frame.image_path {
                let _ = std::fs::remove_file(img_path);
            }
        }
        Ok(Some(html_path))
    }
}

/// 严格校验目录是否为 AeroDive 自身创建的回放运行目录：
/// 名称必须严格匹配 `YYYYMMDD_HHMMSS_<6位小写十六进制>` 且包含启动时必写的 `goal.txt` 标记文件，
/// 防止用户把 `runs_dir` 指向普通资料目录时误删任何无关子目录（同时也能清理中途异常退出的残留 run 目录）！
fn is_aerodive_run_dir(name: &str, path: &Path) -> bool {
    let b = name.as_bytes();
    if b.len() != 22 || b[8] != b'_' || b[15] != b'_' {
        return false;
    }
    let date_ok = b[0..8].iter().all(|c| c.is_ascii_digit());
    let time_ok = b[9..15].iter().all(|c| c.is_ascii_digit());
    let id_ok = b[16..22]
        .iter()
        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c));
    if !(date_ok && time_ok && id_ok) {
        return false;
    }
    path.join("goal.txt").is_file()
}

/// 自动轮转清理最旧的 AeroDive 回放运行目录，最多保留 `max_keep` 条历史记录（绝不碰非 AeroDive 目录）
fn prune_old_runs(runs_root: &Path, max_keep: usize) {
    let Ok(entries) = std::fs::read_dir(runs_root) else {
        return;
    };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path();
            if path.is_dir() {
                let name = e.file_name().to_string_lossy().to_string();
                if is_aerodive_run_dir(&name, &path) {
                    return Some((name, path));
                }
            }
            None
        })
        .collect();
    if dirs.len() <= max_keep {
        return;
    }
    // 目录名以 YYYYMMDD_HHMMSS_xxxxxx 开头，字典序即时间先后顺序
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    let remove_count = dirs.len() - max_keep;
    for (_, old_path) in dirs.into_iter().take(remove_count) {
        let _ = std::fs::remove_dir_all(old_path);
    }
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn render_replay_html(report: &RunReport, frames: &[FrameMeta]) -> String {
    let badge_color = if report.aborted {
        "#ff5252"
    } else if report.success {
        "#00e676"
    } else {
        "#ffab40"
    };
    let badge_text = if report.aborted {
        ui::ABORT.get()
    } else if report.success {
        ui::FINISHED.get()
    } else {
        ui::INCOMPLETE.get()
    };

    let mut cards = String::new();
    for frame in frames {
        let img_b64 = frame
            .image_path
            .as_ref()
            .and_then(|p| std::fs::read(p).ok())
            .map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes))
            .unwrap_or_default();

        let img_html = if !img_b64.is_empty() {
            format!(
                r#"<img class="frame-img" src="data:image/jpeg;base64,{img_b64}" alt="Step {}" />"#,
                frame.step
            )
        } else {
            format!(r#"<div class="no-img">Tier-0 / {}</div>"#,ui::NO_IMAGE.get())
        };
        cards.push_str(&format!(
            r#"<section class="step-card" data-step="{step}">
  <div class="step-head">
    <span class="step-num">{step_label} {step}</span>
    <span class="step-ms">{ms} ms</span>
  </div>
  <div class="step-body">
    <div class="img-wrap">{img_html}</div>
    <div class="meta">
      <div class="label">{reason_label}</div>
      <div class="thought">{thought}</div>
      <div class="label">{result_label}</div>
      <div class="outcome">{outcome}</div>
      <details>
        <summary>{action_label} JSON</summary>
        <pre>{actions}</pre>
      </details>
    </div>
  </div>
</section>"#,
            step_label=ui::STEPS.get(),
            reason_label=ui::REASON.get(),
            result_label=ui::RESULT.get(),
            action_label=ui::ACTION.get(),
            step = frame.step,
            ms = frame.ms,
            thought = html_escape(&frame.thought),
            outcome = html_escape(&frame.outcome),
            actions = html_escape(&frame.actions_json),
        ));
    }

    format!(
        r#"<!DOCTYPE html>
<html lang="{lang}">
<head>
<meta charset="UTF-8" />
<meta name="viewport" content="width=device-width, initial-scale=1.0" />
<title>AeroDive {replay_label} — {goal}</title>
<style>
  :root {{ --bg:#0d1117; --card:#161b22; --border:#2b3240; --fg:#e6edf3; --muted:#8b949e; --accent:#00d2ff; }}
  * {{ box-sizing: border-box; }}
  body {{ margin:0; padding:24px; background:var(--bg); color:var(--fg); font-family:"Microsoft YaHei UI",system-ui,sans-serif; }}
  header {{ max-width:1280px; margin:0 auto 24px; padding:20px 24px; background:var(--card); border:1px solid var(--border); border-radius:14px; display:flex; justify-content:space-between; align-items:center; gap:16px; flex-wrap:wrap; }}
  h1 {{ margin:0 0 6px; font-size:20px; }}
  .sub {{ color:var(--muted); font-size:13px; }}
  .badge {{ padding:6px 14px; border-radius:999px; font-weight:700; font-size:12px; color:#0d1117; background:{badge_color}; }}
  .controls {{ max-width:1280px; margin:0 auto 18px; display:flex; gap:10px; align-items:center; }}
  button {{ background:#21262d; color:var(--fg); border:1px solid var(--border); padding:8px 14px; border-radius:8px; cursor:pointer; font-size:13px; }}
  button:hover {{ border-color:var(--accent); color:var(--accent); }}
  main {{ max-width:1280px; margin:0 auto; display:flex; flex-direction:column; gap:18px; }}
  .step-card {{ background:var(--card); border:1px solid var(--border); border-radius:14px; overflow:hidden; transition:border-color .2s; }}
  .step-card.active {{ border-color:var(--accent); box-shadow:0 0 0 1px var(--accent); }}
  .step-head {{ padding:10px 18px; background:#1c222b; display:flex; justify-content:space-between; font-size:13px; }}
  .step-num {{ color:var(--accent); font-weight:700; }}
  .step-ms {{ color:var(--muted); }}
  .step-body {{ display:grid; grid-template-columns:1.35fr 1fr; gap:18px; padding:16px; }}
  @media (max-width:900px) {{ .step-body {{ grid-template-columns:1fr; }} }}
  .frame-img {{ width:100%; border-radius:8px; border:1px solid var(--border); display:block; }}
  .no-img {{ padding:48px; text-align:center; color:var(--muted); border:1px dashed var(--border); border-radius:8px; }}
  .label {{ font-size:12px; color:var(--muted); margin:8px 0 4px; }}
  .thought {{ font-size:14px; line-height:1.6; }}
  .outcome {{ font-size:13px; color:#7ee787; background:#0f1d17; padding:8px 10px; border-radius:8px; }}
  details {{ margin-top:12px; }}
  summary {{ cursor:pointer; color:var(--accent); font-size:13px; }}
  pre {{ background:#0d1117; padding:10px; border-radius:8px; overflow:auto; font-size:12px; color:#c9d1d9; }}
</style>
</head>
<body>
<header>
  <div>
    <h1>AeroDive v0.4.2 {replay_label} · {goal}</h1>
    <div class="sub">{time_label}: {total_ms} ms · {steps}: {step_count} · Tier-0: {tier0} · {summary_label}: {summary}</div>
  </div>
  <span class="badge">{badge_text}</span>
</header>
<div class="controls">
  <button onclick="playToggle()" id="playBtn">▶ {play_label}</button>
  <button onclick="jump(-1)">◀ {prev_label}</button>
  <button onclick="jump(1)">{next_label} ▶</button>
  <span class="sub" id="counter"></span>
</div>
<main id="timeline">{cards}</main>
<script>
  const cards = Array.from(document.querySelectorAll('.step-card'));
  let cur = 0, timer = null;
  function show(i) {{
    if (!cards.length) return;
    cur = Math.max(0, Math.min(cards.length - 1, i));
    cards.forEach((c, idx) => c.classList.toggle('active', idx === cur));
    cards[cur].scrollIntoView({{ behavior: 'smooth', block: 'center' }});
    document.getElementById('counter').textContent = `{steps}: ${{cur+1}} / ${{cards.length}}`;
  }}
  function jump(d) {{ show(cur + d); }}
  function playToggle() {{
    const btn = document.getElementById('playBtn');
    if (timer) {{ clearInterval(timer); timer = null; btn.textContent = '▶ {play_label}'; return; }}
    btn.textContent = '⏸ {pause_label}';
    timer = setInterval(() => {{
      if (cur + 1 >= cards.length) {{ playToggle(); return; }}
      show(cur + 1);
    }}, 1400);
  }}
  show(0);
</script>
</body>
</html>"#,
        lang=ui::current().tag(),
        steps=ui::STEPS.get(),
        replay_label=ui::REPLAY.get(),
        time_label=ui::TIME.get(),
        summary_label=ui::SUMMARY.get(),
        next_label=ui::NEXT.get(),
        prev_label=ui::PREV.get(),
        play_label=ui::PLAY.get(),
        pause_label=ui::PAUSE.get(),
        goal = html_escape(&report.goal),
        total_ms = report.total_ms,
        step_count = report.steps.len(),
        tier0 = report.used_tier0,
        summary = html_escape(&report.summary),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_prune_old_runs_never_deletes_unrelated_dirs() {
        let root = std::env::temp_dir().join(format!("aerodive_prune_test_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();

        // 1. 普通用户资料目录（名字不符合 run 格式）
        let user_dir = root.join("0000_important_docs");
        std::fs::create_dir_all(&user_dir).unwrap();
        std::fs::write(user_dir.join("notes.txt"), "keep").unwrap();

        // 2. 名字长得像 run 格式但缺少 AeroDive 标记文件的目录
        let fake_run = root.join("20250101_000000_abcdef");
        std::fs::create_dir_all(&fake_run).unwrap();

        // 3. 3 个真正的 AeroDive run 目录
        let r1 = root.join("20250101_000001_a1b2c3");
        let r2 = root.join("20250101_000002_a1b2c4");
        let r3 = root.join("20250101_000003_a1b2c5");
        for d in [&r1, &r2, &r3] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("goal.txt"), "test").unwrap();
        }

        prune_old_runs(&root, 2);

        assert!(user_dir.exists(), "不得删除非 AeroDive 用户目录");
        assert!(fake_run.exists(), "不得删除缺少标记文件的目录");
        assert!(!r1.exists(), "最旧的 AeroDive run 目录应被轮转清理");
        assert!(r2.exists());
        assert!(r3.exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}
