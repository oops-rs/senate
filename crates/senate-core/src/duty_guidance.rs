use sins::Locale;

/// What a duty looks like: the template every duty follows, and one
/// example. A sentence of its own, said wherever a duty is asked for.
pub fn duty_template(locale: Locale) -> &'static str {
    match locale {
        Locale::Zh => {
            "请写成「<仓库/模块> + <具体工作>」，例如 `commons / 飞书审批私信与重启对账`。"
        }
        Locale::En => {
            "Write it as \"<repo/module> + <specific work>\", e.g. `commons / Feishu approval DM and restart reconciliation`."
        }
    }
}
