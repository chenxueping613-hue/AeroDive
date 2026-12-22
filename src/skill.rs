use crate::types::{Action, Rect, UiElement};
use anyhow::Result;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 带 UIA 语义锚点与前景窗口指纹的可复用动作步骤
/// 界面微调时按 UIA 锚点找回按钮；若窗口切错则拒绝盲点死坐标，交由主大脑安全接管
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillStep {
    pub action: Action,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub window_hint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub anchor_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub anchor_control_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub anchor_automation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub fallback_norm: Option<(f32, f32)>,
}

/// 持久化 Skill 记录（同目标去重更新，命中后几乎 0 Token 高速回放）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Skill {
    pub id: String,
    pub name: String,
    pub trigger_goal: String,
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    pub hit_count: u32,
    pub steps: Vec<SkillStep>,
}

pub struct SkillStore {
    dir: PathBuf,
}

impl SkillStore {
    pub fn new(dir: impl AsRef<Path>) -> Self {
        Self {
            dir: dir.as_ref().to_path_buf(),
        }
    }

    pub fn ensure_dir(&self) -> Result<()> {
        if !self.dir.exists() {
            std::fs::create_dir_all(&self.dir)?;
        }
        Ok(())
    }

    pub fn list(&self) -> Vec<Skill> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut skills = Vec::new();
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().and_then(|s| s.to_str()) == Some("json") {
                if let Ok(raw) = std::fs::read_to_string(&p) {
                    if let Ok(skill) = serde_json::from_str::<Skill>(&raw) {
                        skills.push(skill);
                    }
                }
            }
        }
        skills.sort_by(|a, b| b.hit_count.cmp(&a.hit_count).then(a.name.cmp(&b.name)));
        skills
    }

    pub fn save(&self, skill: &Skill) -> Result<PathBuf> {
        self.ensure_dir()?;
        let path = self.dir.join(format!("{}.json", sanitize_filename(&skill.id)));
        let json = serde_json::to_string_pretty(skill)?;
        std::fs::write(&path, json)?;
        Ok(path)
    }

    /// 去重保存：若相同 trigger_goal 已存在，则原地复用原 id 与 hit_count 更新步骤，避免重复堆积 UUID 文件
    pub fn upsert_from_run(&self, goal: &str, steps: Vec<SkillStep>) -> Result<PathBuf> {
        let now = Utc::now().to_rfc3339();
        if let Some(mut existing) = self.match_goal(goal) {
            existing.steps = steps;
            existing.updated_at = now;
            return self.save(&existing);
        }
        let skill = build_skill(goal, None, steps);
        self.save(&skill)
    }

    pub fn find_by_name_or_id(&self, query: &str) -> Option<Skill> {
        let q = query.trim().to_lowercase();
        self.list()
            .into_iter()
            .find(|s| s.id.to_lowercase() == q || s.name.to_lowercase() == q || s.trigger_goal.to_lowercase() == q)
    }

    /// 查找与目标高度匹配的已有 Skill
    pub fn match_goal(&self, goal: &str) -> Option<Skill> {
        let q = normalize_text(goal);
        if q.is_empty() {
            return None;
        }
        for skill in self.list() {
            let trig = normalize_text(&skill.trigger_goal);
            let name = normalize_text(&skill.name);
            if trig == q || name == q {
                return Some(skill);
            }
        }
        None
    }

    pub fn increment_hit(&self, skill: &mut Skill) {
        skill.hit_count += 1;
        skill.updated_at = Utc::now().to_rfc3339();
        let _ = self.save(skill);
    }
}

/// 将单步执行动作连同当时的 UIA 上下文与前景窗口特征转换为可泛化的 SkillStep
pub fn capture_skill_step(
    action: &Action,
    elements: &[UiElement],
    capture_rect: Rect,
    window_title: Option<&str>,
) -> Option<SkillStep> {
    let win_hint = window_title
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    match action {
        Action::Done { .. } | Action::AskUser { .. } | Action::Highlight { .. } => None,
        Action::ClickElement {
            element_id,
            button,
            double,
        } => {
            if let Some(el) = elements.iter().find(|e| e.id == *element_id) {
                let (cx, cy) = el.rect.center();
                let nx = ((cx - capture_rect.x) as f32 / capture_rect.width.max(1) as f32) * 1000.0;
                let ny = ((cy - capture_rect.y) as f32 / capture_rect.height.max(1) as f32) * 1000.0;
                Some(SkillStep {
                    action: Action::LocateAndClick {
                        target: if !el.name.is_empty() {
                            el.name.clone()
                        } else {
                            el.automation_id.clone()
                        },
                        button: *button,
                        double: *double,
                    },
                    window_hint: win_hint,
                    anchor_name: if el.name.is_empty() { None } else { Some(el.name.clone()) },
                    anchor_control_type: Some(el.control_type.clone()),
                    anchor_automation_id: if el.automation_id.is_empty() {
                        None
                    } else {
                        Some(el.automation_id.clone())
                    },
                    fallback_norm: Some((nx.clamp(0.0, 1000.0), ny.clamp(0.0, 1000.0))),
                })
            } else {
                None
            }
        }
        Action::SetElementText {
            element_id,
            text,
            press_enter,
        } => {
            // 为 SetElementText 记录完整 UIA 语义锚点，清除当帧临时 element_id，防止回放写错控件
            if let Some(el) = elements.iter().find(|e| e.id == *element_id) {
                let (cx, cy) = el.rect.center();
                let nx = ((cx - capture_rect.x) as f32 / capture_rect.width.max(1) as f32) * 1000.0;
                let ny = ((cy - capture_rect.y) as f32 / capture_rect.height.max(1) as f32) * 1000.0;
                Some(SkillStep {
                    action: Action::SetElementText {
                        element_id: 0,
                        text: text.clone(),
                        press_enter: *press_enter,
                    },
                    window_hint: win_hint,
                    anchor_name: if el.name.is_empty() { None } else { Some(el.name.clone()) },
                    anchor_control_type: Some(el.control_type.clone()),
                    anchor_automation_id: if el.automation_id.is_empty() {
                        None
                    } else {
                        Some(el.automation_id.clone())
                    },
                    fallback_norm: Some((nx.clamp(0.0, 1000.0), ny.clamp(0.0, 1000.0))),
                })
            } else {
                None
            }
        }
        other => Some(SkillStep {
            action: other.clone(),
            window_hint: win_hint,
            anchor_name: None,
            anchor_control_type: None,
            anchor_automation_id: None,
            fallback_norm: None,
        }),
    }
}

/// 将 SkillStep 解析为当前屏幕上的可执行 Action：
/// 1. 强校验当前前景窗口指纹（含页面/视图前缀，防止跨窗口/跨标签页误命中同 AutomationId 控件）；
/// 2. 联合校验全部已知 UIA 语义锚点（automation_id + name + control_type）且强制唯一命中（len == 1），
///    一旦出现重复 ID 歧义或按钮文案变化（如“状态”变为“更新”）立即返回 None 交由主大脑接管；
/// 3. 仅在无 UIA 元素的纯自绘画面（current_elements 为空）或未录制语义锚点且窗口一致时才允许回退 fallback_norm。
pub fn resolve_skill_step(
    step: &SkillStep,
    current_elements: &[UiElement],
    current_window_title: Option<&str>,
) -> Option<Action> {
    let window_matches = match (&step.window_hint, current_window_title) {
        (Some(expected), Some(actual)) => windows_match_for_skill(expected, actual),
        (Some(_), None) => false,
        (None, _) => true,
    };

    if let Action::SetElementText {
        text, press_enter, ..
    } = &step.action
    {
        // D01: 先强校验窗口再查唯一锚点，彻底杜绝跨窗口同 AutomationId 误写（如发票备注框 -> 联系人搜索框）
        if !window_matches {
            return None;
        }
        if let Some(el) = find_anchor_element(step, current_elements) {
            return Some(Action::SetElementText {
                element_id: el.id,
                text: text.clone(),
                press_enter: *press_enter,
            });
        }
        // SetElementText 找不到唯一 UIA 语义锚点时绝不往旧 element_id 错写，交由主大脑接管
        return None;
    }

    if let Action::LocateAndClick { button, double, .. } = &step.action {
        if !window_matches {
            return None;
        }
        if let Some(el) = find_anchor_element(step, current_elements) {
            return Some(Action::ClickElement {
                element_id: el.id,
                button: *button,
                double: *double,
            });
        }
        // D01: 当页面已有 UIA 控件且步骤录有语义锚点但未唯一命中（如按钮文案由“状态”变为“更新”、或同 ID 重复歧义），
        // 严禁偷偷退回 fallback_norm 盲点旧位置！仅允许纯 0-UIA 自绘画面或无锚点步骤回退坐标。
        let has_semantic_anchor = step
            .anchor_automation_id
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
            || step
                .anchor_name
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
        if !has_semantic_anchor || current_elements.is_empty() {
            if let Some((nx, ny)) = step.fallback_norm {
                return Some(Action::ClickNorm {
                    x: nx,
                    y: ny,
                    button: *button,
                    double: *double,
                });
            }
        }
        return None;
    }

    if let Action::ClickElement {
        element_id,
        button,
        double,
    } = &step.action
    {
        if !window_matches {
            return None;
        }
        if step.anchor_automation_id.is_some() || step.anchor_name.is_some() {
            let el = find_anchor_element(step, current_elements)?;
            return Some(Action::ClickElement {
                element_id: el.id,
                button: *button,
                double: *double,
            });
        }
        if current_elements.iter().any(|e| e.id == *element_id) {
            return Some(step.action.clone());
        }
        return None;
    }

    // 对纯坐标动作及依赖前景焦点的键盘/滚轮动作同样校验窗口上下文，防止弹窗抢焦点后盲打错窗
    match &step.action {
        Action::ClickNorm { .. }
        | Action::ClickAbs { .. }
        | Action::DragNorm { .. }
        | Action::TypeText { .. }
        | Action::Hotkey { .. }
        | Action::Scroll { .. }
            if !window_matches =>
        {
            None
        }
        _ => Some(step.action.clone()),
    }
}

fn find_anchor_element<'a>(
    step: &SkillStep,
    current_elements: &'a [UiElement],
) -> Option<&'a UiElement> {
    let expected_aid = step
        .anchor_automation_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let expected_name = step
        .anchor_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| match &step.action {
            Action::LocateAndClick { target, .. } => {
                let t = target.trim();
                if t.is_empty()
                    || expected_aid
                        .map(|aid| aid.eq_ignore_ascii_case(t))
                        .unwrap_or(false)
                {
                    None
                } else {
                    Some(t)
                }
            }
            _ => None,
        });
    let expected_type = step
        .anchor_control_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if expected_aid.is_none() && expected_name.is_none() {
        return None;
    }

    // 微软 UIA 仅保证 AutomationId 在同级元素内唯一：必须联合校验全部已知身份字段（ID + 名称 + 控件类型），
    // 且强制要求全窗口唯一匹配（len == 1），杜绝多输入框同 ID 歧义与同 ID 按钮文案变更误点
    let matches: Vec<&UiElement> = current_elements
        .iter()
        .filter(|e| {
            if let Some(aid) = expected_aid {
                if e.automation_id.trim() != aid {
                    return false;
                }
            }
            if let Some(name) = expected_name {
                if !e.name.trim().eq_ignore_ascii_case(name) {
                    return false;
                }
            }
            if let Some(ct) = expected_type {
                if !e.control_type.trim().eq_ignore_ascii_case(ct) {
                    return false;
                }
            }
            true
        })
        .collect();

    if matches.len() == 1 {
        Some(matches[0])
    } else {
        None
    }
}

fn windows_match_for_skill(expected: &str, actual: &str) -> bool {
    fn strip_dirty(s: &str) -> &str {
        s.trim()
            .trim_start_matches(['*', '•', '●', '·'])
            .trim()
    }
    let exp_clean = strip_dirty(expected);
    let act_clean = strip_dirty(actual);
    let e = normalize_text(exp_clean);
    let a = normalize_text(act_clean);
    if e.is_empty() {
        return true;
    }
    if a.is_empty() {
        return false;
    }
    if e == a {
        return true;
    }
    // 仅当录制指纹本身是纯应用名（不含文档/页面标题分隔符，如 "记事本" / "Edge"）时允许后缀包含匹配；
    // 若录制了具体视图/页面标题（如 "发票管理 - ERP"），切到同应用下不同页面（如 "联系人 - ERP"）必须拒绝匹配！
    let exp_has_view_sep = exp_clean.contains('-') || exp_clean.contains('—') || exp_clean.contains('|');
    if !exp_has_view_sep {
        if a.contains(&e) {
            return true;
        }
        if let Some(tail_a) = act_clean.rsplit(['-', '—', '|']).next().map(normalize_text) {
            if !tail_a.is_empty() && tail_a == e {
                return true;
            }
        }
    }
    false
}

pub fn build_skill(goal: &str, name: Option<&str>, steps: Vec<SkillStep>) -> Skill {
    let id = uuid::Uuid::new_v4().to_string()[..8].to_string();
    let now = Utc::now().to_rfc3339();
    Skill {
        id,
        name: name.unwrap_or(goal).trim().to_string(),
        trigger_goal: goal.trim().to_string(),
        created_at: now.clone(),
        updated_at: now,
        hit_count: 0,
        steps,
    }
}

fn normalize_text(s: &str) -> String {
    s.trim()
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace() && !"，。！？,.!?".contains(*c))
        .collect()
}

fn sanitize_filename(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::MouseButton;

    #[test]
    fn test_skill_anchor_resolution_and_window_guard() {
        let step = SkillStep {
            action: Action::LocateAndClick {
                target: "提交".into(),
                button: MouseButton::Left,
                double: false,
            },
            window_hint: Some("财务审批 - Edge".into()),
            anchor_name: Some("提交".into()),
            anchor_control_type: Some("Button".into()),
            anchor_automation_id: None,
            fallback_norm: Some((500.0, 500.0)),
        };
        let els = vec![UiElement {
            id: 42,
            control_type: "Button".into(),
            name: "提交".into(),
            automation_id: String::new(),
            value: String::new(),
            rect: Rect::new(300, 400, 120, 40),
            is_enabled: true,
            is_offscreen: false,
        }];
        // UIA 命中时优先点击精确元素
        match resolve_skill_step(&step, &els, Some("财务审批 - Edge")) {
            Some(Action::ClickElement { element_id, .. }) => assert_eq!(element_id, 42),
            other => panic!("expected ClickElement, got {other:?}"),
        }
        // UIA 未命中且窗口切错时，必须拒绝回退到死坐标
        assert!(resolve_skill_step(&step, &[], Some("完全无关的微信窗口")).is_none());
        // D01: 同应用下切换到不同页面/标签页（“财务审批 - Edge” -> “报销单 - Edge”）时，也必须拒绝匹配与盲点！
        assert!(resolve_skill_step(&step, &[], Some("报销单 - Edge")).is_none());
        // UIA 未命中（纯 0-UIA 自绘画面）且窗口完全一致（含未保存 * 标记）时，允许回退归一化坐标
        assert!(matches!(
            resolve_skill_step(&step, &[], Some("*财务审批 - Edge")),
            Some(Action::ClickNorm { .. })
        ));

        // SetElementText 录制与重绑定测试：旧 ID=3 变化到新 ID=19，必须准确重绑至 19；丢失锚点时返回 None
        let recorded_els = vec![UiElement {
            id: 3,
            control_type: "Edit".into(),
            name: "搜索框".into(),
            automation_id: "search_input".into(),
            value: String::new(),
            rect: Rect::new(100, 50, 200, 32),
            is_enabled: true,
            is_offscreen: false,
        }];
        let sk_set = capture_skill_step(
            &Action::SetElementText {
                element_id: 3,
                text: "Rust".into(),
                press_enter: true,
            },
            &recorded_els,
            Rect::new(0, 0, 1920, 1080),
            Some("浏览器"),
        )
        .expect("should record SetElementText");

        let shifted_els = vec![UiElement {
            id: 19,
            control_type: "Edit".into(),
            name: "搜索框".into(),
            automation_id: "search_input".into(),
            value: String::new(),
            rect: Rect::new(120, 60, 200, 32),
            is_enabled: true,
            is_offscreen: false,
        }];
        match resolve_skill_step(&sk_set, &shifted_els, Some("浏览器")) {
            Some(Action::SetElementText { element_id, text, .. }) => {
                assert_eq!(element_id, 19);
                assert_eq!(text, "Rust");
            }
            other => panic!("expected rebound SetElementText(19), got {other:?}"),
        }
        assert!(resolve_skill_step(&sk_set, &[], Some("浏览器")).is_none());

        // TypeText / Hotkey / Scroll 在窗口被弹窗抢走焦点时必须拒绝盲打，交回主大脑接管
        let sk_type = SkillStep {
            action: Action::TypeText {
                text: "hello".into(),
                press_enter: true,
                clear_first: false,
            },
            anchor_name: None,
            anchor_control_type: None,
            anchor_automation_id: None,
            fallback_norm: None,
            window_hint: Some("记事本".into()),
        };
        assert!(resolve_skill_step(&sk_type, &[], Some("系统更新弹窗")).is_none());
        assert!(resolve_skill_step(&sk_type, &[], Some("无标题 - 记事本")).is_some());

        let sk_hotkey = SkillStep {
            action: Action::Hotkey {
                keys: vec!["ctrl".into(), "w".into()],
            },
            anchor_name: None,
            anchor_control_type: None,
            anchor_automation_id: None,
            fallback_norm: None,
            window_hint: Some("Edge".into()),
        };
        assert!(resolve_skill_step(&sk_hotkey, &[], Some("微信")).is_none());
        assert!(resolve_skill_step(&sk_hotkey, &[], Some("首页 - Edge")).is_some());
    }

    #[test]
    fn test_d01_skill_rejects_cross_window_duplicate_id_and_button_label_drift() {
        // 场景 1：发票备注框切换到联系人搜索框，AutomationId 相同（即使跨窗或同应用切页），绝不能误选搜索框
        let invoice_step = SkillStep {
            action: Action::SetElementText {
                element_id: 0,
                text: "报销说明".into(),
                press_enter: false,
            },
            window_hint: Some("发票编辑 - ERP".into()),
            anchor_name: Some("发票备注".into()),
            anchor_control_type: Some("Edit".into()),
            anchor_automation_id: Some("common_input".into()),
            fallback_norm: Some((300.0, 400.0)),
        };
        let contact_search_same_id = vec![UiElement {
            id: 8,
            control_type: "Edit".into(),
            name: "联系人搜索".into(),
            automation_id: "common_input".into(),
            value: String::new(),
            rect: Rect::new(100, 100, 240, 32),
            is_enabled: true,
            is_offscreen: false,
        }];
        assert!(
            resolve_skill_step(&invoice_step, &contact_search_same_id, Some("联系人 - ERP")).is_none(),
            "跨页面同 AutomationId 必须拒绝"
        );
        // 即使窗口不同且控件名意外同名，窗口校验仍须拦截
        let same_name_other_win = vec![UiElement {
            id: 9,
            control_type: "Edit".into(),
            name: "发票备注".into(),
            automation_id: "common_input".into(),
            value: String::new(),
            rect: Rect::new(100, 100, 240, 32),
            is_enabled: true,
            is_offscreen: false,
        }];
        assert!(
            resolve_skill_step(&invoice_step, &same_name_other_win, Some("通讯录窗口")).is_none(),
            "跨窗口同 ID 同名也必须拒绝"
        );

        // 场景 2：当前窗口出现两个相同 AutomationId 的输入框（存在歧义），必须立即返回 None 绝不盲选第一个
        let dup_inputs = vec![
            UiElement {
                id: 11,
                control_type: "Edit".into(),
                name: "发票备注".into(),
                automation_id: "common_input".into(),
                value: String::new(),
                rect: Rect::new(100, 100, 240, 32),
                is_enabled: true,
                is_offscreen: false,
            },
            UiElement {
                id: 12,
                control_type: "Edit".into(),
                name: "发票备注".into(),
                automation_id: "common_input".into(),
                value: String::new(),
                rect: Rect::new(100, 160, 240, 32),
                is_enabled: true,
                is_offscreen: false,
            },
        ];
        assert!(
            resolve_skill_step(&invoice_step, &dup_inputs, Some("发票编辑 - ERP")).is_none(),
            "多控件复用相同 AutomationId 出现歧义时必须停止"
        );

        // 场景 3（Skydive 社区真实故障）：原“状态”按钮被替换为“更新”按钮且 AutomationId 未变，
        // 绝不能通过 AutomationId 命中，也绝不能回退到 fallback_norm 生成点击动作！
        let status_btn_step = SkillStep {
            action: Action::LocateAndClick {
                target: "状态".into(),
                button: MouseButton::Left,
                double: false,
            },
            window_hint: Some("控制台 - App".into()),
            anchor_name: Some("状态".into()),
            anchor_control_type: Some("Button".into()),
            anchor_automation_id: Some("toolbar_action_btn".into()),
            fallback_norm: Some((820.0, 120.0)),
        };
        let replaced_with_update = vec![UiElement {
            id: 21,
            control_type: "Button".into(),
            name: "更新".into(),
            automation_id: "toolbar_action_btn".into(),
            value: String::new(),
            rect: Rect::new(800, 100, 90, 36),
            is_enabled: true,
            is_offscreen: false,
        }];
        assert!(
            resolve_skill_step(&status_btn_step, &replaced_with_update, Some("控制台 - App")).is_none(),
            "按钮文案由状态变为更新时必须拒绝点击，也不能回退死坐标"
        );
    }
}
