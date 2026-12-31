//! Shell chrome localization: the shell's user-visible strings in the two
//! locales the framework ships (zh-CN, en).
//!
//! A flat message table behind a locale. [`t`] returns the localized text, or
//! the key itself when there is none — a missing
//! translation is visible in the UI, never a blank.
//!
//! The locale is a user setting (`ui.locale`) and defaults from the harness
//! profile's `locale`; the live one lives on [`crate::shell::HarnessShell`],
//! which offers `tr`/`trf` so call sites stay short.

/// A UI locale. The shell ships two; anything unrecognised reads as the
/// default (a hand-edited settings file must not blank the UI).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Locale {
    #[default]
    ZhCn,
    En,
}

impl Locale {
    /// Parses a stored locale code (`zh-CN`, `en`, `en-US`, …).
    pub fn from_code(code: &str) -> Self {
        match code.to_ascii_lowercase().as_str() {
            "en" | "en-us" | "en-gb" => Self::En,
            _ => Self::ZhCn,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::ZhCn => "zh-CN",
            Self::En => "en",
        }
    }
}

/// `(key, zh-CN, en)`.
type Msg = (&'static str, &'static str, &'static str);

const MESSAGES: &[Msg] = &[
    // -- shell chrome --
    ("shell.diagnostics", "诊断", "Diagnostics"),
    ("shell.settings", "设置", "Settings"),
    ("shell.plugins", "插件", "Plugins"),
    ("shell.no_sessions", "（无会话）", "(no sessions)"),
    ("shell.new_project", "新建工程", "New project"),
    ("shell.attention", "{count} 个等待处理", "{count} waiting"),
    ("shell.show_viewport", "视口", "Viewport"),
    ("shell.show_column", "返回会话", "Back to session"),
    ("shell.undo", "撤销", "Undo"),
    ("shell.redo", "重做", "Redo"),
    ("shell.save", "存档", "Save"),
    ("shell.load", "开档", "Open"),
    ("shell.import", "导入", "Import"),
    ("shell.open_external", "在外部打开", "Open externally"),
    ("shell.export", "导出工程", "Export project"),
    // The in-app file picker (the web's OPFS storage has no OS dialog).
    ("shell.pick_save", "存档到…", "Save to…"),
    ("shell.pick_open", "开档", "Open"),
    ("shell.pick_name_placeholder", "文件名", "File name"),
    ("shell.pick_loading", "加载中…", "Loading…"),
    ("shell.pick_empty", "（空）", "(empty)"),
    ("shell.pick_source_browser", "浏览器存储", "Browser storage"),
    ("shell.pick_confirm_overwrite", "覆盖", "Overwrite"),
    ("shell.guest_signin", "访客 · 点击登录", "Guest · click to sign in"),
    ("shell.plan_progress", "计划 {done}/{total}", "Plan {done}/{total}"),
    (
        "shell.clarify_prompt",
        "AI 需要补充信息，请回答以下问题（通过输入框提交）：",
        "The AI needs more information — answer below (submitted through the input):",
    ),
    (
        "shell.plan_rejected",
        "plan {index}：验证未通过，等你决定",
        "plan {index}: verification failed, your call",
    ),
    ("shell.accept", "接受", "Accept"),
    ("shell.reject", "回滚", "Roll back"),
    ("shell.modify", "修改", "Modify"),
    (
        "shell.no_sessions_in_project",
        "工程「{name}」还没有会话",
        "Project \"{name}\" has no sessions yet",
    ),
    (
        "shell.sessions_note",
        "会话的创建与事件日志随会话内核落地；项目层已把工程目录与清单读进来了",
        "Session creation and event logs come with the session kernel; the project layer has read the project directory and manifest.",
    ),
    // -- composer --
    (
        "composer.placeholder",
        "描述你想做的改动，回车发送…",
        "Describe the change you want, Enter to send…",
    ),
    // -- status / plan / block vocabulary (model.rs) --
    ("status.idle", "空闲", "Idle"),
    ("status.running", "运行中", "Running"),
    ("status.awaiting_user", "等待确认", "Needs you"),
    ("status.error", "出错", "Error"),
    ("step.pending", "待办", "Pending"),
    ("step.in_progress", "进行中", "In progress"),
    ("step.done", "完成", "Done"),
    ("plan.none", "无", "None"),
    ("plan.proposed", "已提议", "Proposed"),
    ("plan.executing", "执行中", "Executing"),
    ("plan.verifying", "验证中", "Verifying"),
    ("plan.settled", "已接受", "Settled"),
    ("plan.contingent", "待审查", "Contingent"),
    ("plan.rejected", "已回滚", "Rejected"),
    ("plan.clarify", "待补充", "Clarify"),
    ("entry.thinking", "思考", "Thinking"),
    ("entry.plan", "计划", "Plan"),
    ("entry.retry", "重试", "Retry"),
    ("toolkind.read", "读取", "Read"),
    ("toolkind.edit", "修改", "Edit"),
    ("toolkind.delete", "删除", "Delete"),
    ("toolkind.move", "移动", "Move"),
    ("toolkind.search", "搜索", "Search"),
    ("toolkind.execute", "执行", "Run"),
    ("toolkind.think", "思考", "Think"),
    ("toolkind.fetch", "获取", "Fetch"),
    ("toolkind.other", "工具", "Tool"),
    ("permission.ask", "逐项询问", "Ask each time"),
    ("permission.accept_low_risk", "自动接受低风险", "Accept low risk"),
    ("permission.plan_only", "只规划", "Plan only"),
    ("permission.full_access", "完全放行", "Full access"),
    ("approval.needs_you", "需要确认", "Needs your approval"),
    ("approval.allow_once", "允许一次", "Allow once"),
    ("approval.allow_always", "始终允许…", "Always allow…"),
    ("approval.reject", "拒绝", "Reject"),
    ("approval.always_scope", "始终允许的范围：", "Always allow:"),
    ("approval.scope_session", "本会话内此类调用", "calls like this, this session"),
    ("approval.scope_kind", "今后所有此类操作", "every action of this kind"),
    ("approval.cancel", "返回", "Back"),
    ("approval.type_to_refuse", "或直接输入要改成什么", "or type what to do instead"),
    ("queue.count", "已排队 {count} 条", "{count} queued"),
    ("composer.context", "上下文 {percent}%", "Context {percent}%"),
    ("sidebar.filter", "过滤会话…", "Filter sessions…"),
    ("sidebar.earlier", "较早（{count}）", "Earlier ({count})"),
    ("sidebar.nothing", "没有匹配的会话", "No sessions match"),
    ("session.rename", "重命名", "Rename"),
    ("session.fork", "分叉为新会话", "Fork into a new session"),
    ("session.archive", "归档", "Archive"),
    ("session.delete", "删除…", "Delete…"),
    ("session.delete_confirm", "再点一次，永久删除", "Click again to delete for good"),
    ("stream.empty", "描述你要做的修改，开始一段对话", "Describe a change to start"),
    ("command.placeholder", "输入命令…", "Type a command…"),
    ("command.none", "没有匹配的命令", "No matching command"),
    ("command.toggle_sidebar", "显示或隐藏侧栏", "Toggle sidebar"),
    ("command.toggle_dock", "显示或隐藏右侧面板", "Toggle right dock"),
    ("command.cycle_permission_mode", "切换权限档位", "Cycle permission mode"),
    ("command.jump_to_end", "回到对话底部", "Jump to end of conversation"),
    ("command.next_session", "下一个会话", "Next session"),
    ("command.previous_session", "上一个会话", "Previous session"),
    ("command.toggle_theme", "切换明暗主题", "Toggle light and dark theme"),
    ("command.open_settings", "打开设置", "Open settings"),
    ("command.switch_model", "切换模型", "Switch model"),
    ("model.title", "模型", "Models"),
    ("model.add", "添加模型", "Add model"),
    ("model.edit", "修改模型", "Edit model"),
    ("model.manage", "管理模型…", "Manage models…"),
    ("model.default", "默认", "Default"),
    (
        "model.none",
        "还没有配置模型。添加一个 OpenAI 兼容的接口，会话就可以选用它。",
        "No model yet. Add an OpenAI-compatible endpoint and sessions can run on it.",
    ),
    ("model.name", "名称", "Name"),
    ("model.name_placeholder", "例如 DeepSeek", "e.g. DeepSeek"),
    ("model.endpoint", "接口地址", "Endpoint"),
    ("model.model", "模型 ID", "Model ID"),
    ("model.model_placeholder", "接口认识的模型名", "The model name the endpoint knows"),
    ("model.key", "API Key", "API key"),
    ("model.key_placeholder", "粘贴密钥", "Paste the key"),
    ("model.key_saved", "已保存，留空则不变", "Saved; leave empty to keep it"),
    ("model.key_env", "密钥环境变量", "Key variable"),
    (
        "model.key_note",
        "密钥存放在设置文件旁的 credentials.json 中，不写入设置文件；设置了环境变量时以环境变量为准。",
        "The key is kept in credentials.json next to the settings file, not in it; the environment variable wins when it is set.",
    ),
    ("model.image_input", "图片输入", "Image input"),
    ("model.image_yes", "支持", "Supported"),
    ("model.image_no", "仅文本", "Text only"),
    ("model.save", "保存", "Save"),
    ("model.cancel", "取消", "Cancel"),
    ("command.reduce_motion", "减少动效", "Reduce motion"),
    ("command.toggle_tools", "展开或折叠全部工具输出", "Unfold or fold all tool output"),
    ("command.restore_motion", "恢复动效", "Restore motion"),
    ("age.now", "刚刚", "now"),
    ("age.minutes", "{count} 分钟", "{count}m"),
    ("age.hours", "{count} 小时", "{count}h"),
    ("age.days", "{count} 天", "{count}d"),
    ("age.weeks", "{count} 周", "{count}w"),
    ("panel.script_load_failed", "脚本面板加载失败：{error}", "The script panel failed to load: {error}"),
    ("panel.script_view_failed", "脚本视图错误：{error}", "Script view error: {error}"),
    ("command.new_session", "新建会话", "New session"),
    ("command.stop_turn", "停止当前回合", "Stop the turn"),
    ("command.switch_session", "切换到会话：{title}", "Go to session: {title}"),
    ("rewind.prompt", "回退到这条消息：修改后回车，或选择回退方式", "Rewind to this message: edit and press Enter, or choose how"),
    ("rewind.conversation", "只回退对话", "Rewind conversation only"),
    ("rewind.state", "回退并恢复产品状态", "Rewind and restore the product"),
    ("rewind.fork", "分叉为新会话", "Fork into a new session"),
    ("stream.jump_to_end", "回到底部", "Jump to end"),
    ("stream.earlier_lines", "… 前面还有 {count} 行", "… {count} earlier lines"),
    ("stream.more_lines", "… 后面还有 {count} 行", "… {count} more lines"),
    ("tool.awaiting_approval", "等待批准", "Awaiting approval"),
    ("tool.running", "运行中", "Running"),
    ("tool.done", "完成", "Done"),
    ("tool.failed", "失败", "Failed"),
    ("tool.cancelled", "已取消", "Cancelled"),
    ("tool.rejected", "已拒绝", "Rejected"),
    // -- plugins panel --
    ("plugins.enabled", "启用", "Enabled"),
    ("plugins.disabled", "已禁用", "Disabled"),
    ("plugins.disable", "禁用", "Disable"),
    (
        "plugins.not_shared",
        "未共享插件装载结果",
        "Plugin load result not shared",
    ),
    ("plugins.rejected", "{name} 拒绝装载", "{name} rejected"),
    // -- diagnostics panel --
    ("diagnostics.product", "产品", "Product"),
    ("diagnostics.theme", "主题", "Theme"),
    ("diagnostics.projects", "项目数", "Projects"),
    ("diagnostics.sessions", "会话数", "Sessions"),
    (
        "diagnostics.sessions_in_project",
        "{count}（打开项目 {name}）",
        "{count} (open project {name})",
    ),
    ("diagnostics.panels", "面板数", "Panels"),
    ("diagnostics.script_panels", "脚本面板", "Script panels"),
    (
        "diagnostics.mounted_errors",
        "已挂载 {mounted}，错误 {errors}",
        "mounted {mounted}, errors {errors}",
    ),
    ("diagnostics.viewport_frames", "视口帧", "Viewport frames"),
    ("diagnostics.settings", "设置", "Settings"),
    ("diagnostics.settings_unconnected", "未连接", "not connected"),
    ("diagnostics.account", "账号", "Account"),
    ("diagnostics.guest", "访客", "Guest"),
    // -- settings dialog --
    ("settings.theme", "主题", "Theme"),
    ("settings.font", "字体", "Font"),
    ("settings.font.small", "小", "Small"),
    ("settings.font.normal", "标准", "Normal"),
    ("settings.font.large", "大", "Large"),
    ("settings.font.family", "字体族", "Family"),
    (
        "settings.font.placeholder",
        "字体族名称，回车应用",
        "Font family name, Enter to apply",
    ),
    ("settings.locale", "语言", "Language"),
    ("settings.locale.zh", "中文", "Chinese"),
    ("settings.locale.en", "英文", "English"),
    ("settings.theme_dark", "深色", "Dark"),
    ("settings.theme_light", "浅色", "Light"),
    ("settings.motion", "动效", "Motion"),
    ("settings.motion_full", "完整", "Full"),
    ("settings.motion_reduced", "减少", "Reduced"),
    (
        "settings.memory_mode",
        "内存模式（未连接设置存储）",
        "In-memory (no settings store connected)",
    ),
];

/// The localized text for `key`, or the
/// key itself so a gap is visible rather than silent. The result lives as
/// long as `key` (known messages are `'static`).
pub fn t(locale: Locale, key: &str) -> &str {
    match MESSAGES.iter().find(|(k, _, _)| *k == key) {
        Some((_, zh, en)) => match locale {
            Locale::ZhCn => zh,
            Locale::En => en,
        },
        None => key,
    }
}

/// [`t`] with `{name}` substitution: `args` carries bare names, so a
/// message reads `"Plan {done}/{total}"` and the call passes `"done"`.
pub fn t_replace(locale: Locale, key: &str, args: &[(&str, &str)]) -> String {
    let mut out = t(locale, key).to_string();
    for (name, value) in args {
        out = out.replace(&format!("{{{name}}}"), value);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_locale_resolves_every_key() {
        let keys: Vec<&str> = MESSAGES.iter().map(|(k, _, _)| *k).collect();
        for key in &keys {
            for locale in [Locale::ZhCn, Locale::En] {
                let text = t(locale, key);
                assert_ne!(text, *key, "{key} is missing its translation");
                assert!(!text.is_empty(), "{key} is empty");
            }
        }
    }

    #[test]
    fn an_unknown_key_reads_as_the_key() {
        assert_eq!(t(Locale::En, "no.such.key"), "no.such.key");
    }

    #[test]
    fn locale_codes_round_trip_and_unknown_reads_as_default() {
        assert_eq!(Locale::from_code("zh-CN"), Locale::ZhCn);
        assert_eq!(Locale::from_code("en-US"), Locale::En);
        assert_eq!(Locale::from_code("fr"), Locale::ZhCn);
        assert_eq!(Locale::ZhCn.code(), "zh-CN");
        assert_eq!(Locale::En.code(), "en");
    }

    #[test]
    fn replacement_fills_every_placeholder() {
        let out = t_replace(
            Locale::ZhCn,
            "shell.plan_progress",
            &[("done", "3"), ("total", "12")],
        );
        assert_eq!(out, "计划 3/12");
        let out = t_replace(Locale::En, "shell.plan_progress", &[("done", "3"), ("total", "12")]);
        assert_eq!(out, "Plan 3/12");
    }

    /// Every key the shell asks for exists: a missing one would show its own
    /// name on screen, and only on the screen that uses it.
    #[test]
    fn every_key_the_sources_ask_for_is_in_the_table() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let known: std::collections::HashSet<&str> = MESSAGES.iter().map(|(k, _, _)| *k).collect();
        let mut asked = 0;
        for file in std::fs::read_dir(dir).unwrap() {
            let path = file.unwrap().path();
            let source = std::fs::read_to_string(&path).unwrap();
            // The table itself and the tests around it name keys that are
            // not asked for.
            if path.file_name().is_some_and(|name| name == "i18n.rs") {
                continue;
            }
            for call in ["tr(\"", "trf(\"", "t(locale, \"", "t(self.locale, \"", "t_replace(locale, \""] {
                for (at, _) in source.match_indices(call) {
                    let rest = &source[at + call.len()..];
                    let key = &rest[..rest.find('"').unwrap()];
                    // A key is dotted lowercase; anything else is not one.
                    if !key.contains('.') || key.contains(' ') {
                        continue;
                    }
                    asked += 1;
                    assert!(known.contains(key), "{key} is used in {} but not translated", path.display());
                }
            }
        }
        assert!(asked > 50, "the scan found the calls ({asked})");
    }
}
