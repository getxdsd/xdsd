//! 服务可用性徽章（SVG）。
//!
//! 纯字符串拼接，不引模板引擎：形制固定、一块矩形两段文字，为此拉一个模板依赖不值。
//! 产物必须小（目标 < 2KB）——它会被贴到 README 里，体积直接影响加载。
//!
//! 两个形态共用一套渲染，差别只在调用方给的值：
//! - 可用状态：值是 [`text`] 出来的状态词（`可用` / `可用率 99.98%`）；
//! - 实例占比：值是 `健康/总数`。
//!
//! 名字来自 URL，**必须转义**：SVG 能内联 `<script>`，把未转义的输入拼进去就是
//! 一个反射型 XSS。控制字符也要剔掉，XML 1.0 不接受它们，会让浏览器整块解析失败
//! （表现为徽章裂图）。

use crate::availability::State;

/// 文案语言。
///
/// 徽章是给外部看的（README、看板），所以默认英文——中文靠查询参数显式要。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Zh,
    En,
}

impl Lang {
    /// 从 `?lang=` 解析。认不出的一律按英文，不报错。
    ///
    /// 徽章会因为一个参数拼错就裂图，那是拿「严格」换「难看」，不值得。
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
            Some("zh" | "zh-cn" | "zh-hans" | "cn") => Self::Zh,
            _ => Self::En,
        }
    }
}

/// 状态文案。
pub fn text(state: State, lang: Lang) -> &'static str {
    match (state, lang) {
        (State::Up, Lang::Zh) => "可用",
        (State::Degraded, Lang::Zh) => "降级",
        (State::Down, Lang::Zh) => "不可用",
        (State::Unknown, Lang::Zh) => "未知",
        (State::Up, Lang::En) => "up",
        (State::Degraded, Lang::En) => "degraded",
        (State::Down, Lang::En) => "down",
        (State::Unknown, Lang::En) => "unknown",
    }
}

/// 徽章底色。
fn color(state: State) -> &'static str {
    match state {
        State::Up => "#4c1",
        State::Degraded => "#dfb317",
        State::Down => "#e05d44",
        State::Unknown => "#9f9f9f",
    }
}

/// 渲染一枚徽章。
///
/// `label` 一般是服务名，`value` 是要显示的内容，`state` 只决定颜色——文案由调用方
/// 决定，因为两个形态的值形状不同（状态词 vs `7/10`），在这里分支会让渲染器知道
/// 太多业务。
pub fn render(label: &str, value: &str, state: State) -> String {
    let label = escape(label);
    let value = escape(value);

    let label_width = text_width(&label) + 12;
    let value_width = text_width(&value) + 12;
    let total = label_width + value_width;
    let label_center = label_width / 2;
    let value_center = label_width + value_width / 2;

    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{total}" height="20" role="img" aria-label="{label}: {value}"><title>{label}: {value}</title><g><rect width="{label_width}" height="20" fill="#555"/><rect x="{label_width}" width="{value_width}" height="20" fill="{color}"/></g><g fill="#fff" text-anchor="middle" font-family="Verdana,Geneva,DejaVu Sans,sans-serif" font-size="11"><text x="{label_center}" y="14">{label}</text><text x="{value_center}" y="14">{value}</text></g></svg>"##,
        color = color(state),
    )
}

/// 粗略字宽：Verdana 11px 平均每字符约 7px，非 ASCII 按 11px 估。
///
/// 不追求像素级精确——宽一点只是留白多，窄了会截字，所以往上估。
fn text_width(text: &str) -> usize {
    let width: usize = text
        .chars()
        .map(|ch| if ch.is_ascii() { 7 } else { 11 })
        .sum();
    width.max(20)
}

/// XML 转义，顺手剔掉控制字符。
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            // XML 1.0 不接受这些，留着会让整份 SVG 解析失败
            ch if ch.is_control() => {}
            ch => out.push(ch),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_each_state_with_its_colour() {
        let up = render("orders", "up (3)", State::Up);
        assert!(up.contains("#4c1"), "{up}");
        assert!(up.contains("up (3)"), "{up}");

        let down = render("orders", "down", State::Down);
        assert!(down.contains("#e05d44"), "{down}");
        assert!(down.contains(">down<"), "{down}");

        let unknown = render("orders", "unknown", State::Unknown);
        assert!(unknown.contains("#9f9f9f"), "{unknown}");

        let degraded = render("orders", "2/3", State::Degraded);
        assert!(degraded.contains("#dfb317"), "{degraded}");
        assert!(degraded.contains("2/3"), "{degraded}");
    }

    #[test]
    fn state_words_are_translated() {
        assert_eq!(text(State::Up, Lang::Zh), "可用");
        assert_eq!(text(State::Down, Lang::Zh), "不可用");
        assert_eq!(text(State::Degraded, Lang::Zh), "降级");
        assert_eq!(text(State::Unknown, Lang::Zh), "未知");
        assert_eq!(text(State::Up, Lang::En), "up");
    }

    #[test]
    fn lang_parsing_is_forgiving() {
        assert_eq!(Lang::parse(Some("zh-cn")), Lang::Zh);
        assert_eq!(Lang::parse(Some(" ZH ")), Lang::Zh);
        assert_eq!(Lang::parse(Some("en")), Lang::En);
        // 认不出、没给，都按英文：徽章不该因为参数拼错就裂图
        assert_eq!(Lang::parse(Some("klingon")), Lang::En);
        assert_eq!(Lang::parse(None), Lang::En);
    }

    /// 中文比英文宽：字号不变，靠的是宽度估算把中文字符按 11px 算。
    #[test]
    fn chinese_takes_more_room_than_ascii() {
        let zh = render("订单", "降级", State::Degraded);
        assert!(zh.contains("降级"), "{zh}");
        assert!(text_width("可用") > text_width("up"));
    }

    #[test]
    fn output_stays_small() {
        let svg = render(
            "a-rather-long-service-name-for-the-badge",
            "70/100",
            State::Degraded,
        );
        assert!(svg.len() < 2048, "徽章体积 {} 超了 2KB", svg.len());
    }

    /// 名字来自 URL：不转义就是一个反射型 XSS。
    #[test]
    fn user_input_is_escaped() {
        let svg = render("<script>alert(1)</script>", "down", State::Down);
        assert!(!svg.contains("<script>"), "{svg}");
        assert!(svg.contains("&lt;script&gt;"), "{svg}");
    }

    #[test]
    fn control_characters_are_dropped() {
        let svg = render("a\u{0}b\nc", "up", State::Up);
        assert!(!svg.contains('\u{0}'), "不能留 NUL");
        assert!(svg.contains("abc"), "{svg}");
    }

    #[test]
    fn width_grows_with_text() {
        assert!(text_width("orders") < text_width("orders-and-payments"));
        // 极短的文字也有最小宽度，否则会挤成一团
        assert_eq!(text_width(""), 20);
    }
}
