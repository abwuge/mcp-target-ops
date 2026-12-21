pub(super) fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Single-pass `@@PLACEHOLDER@@` template substitution.
/// Replacement values are copied straight to the output and never rescanned,
/// preventing second-order placeholder injection.
pub(super) fn render_template(template: &str, replacements: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("@@") {
        out.push_str(&rest[..start]);
        let after_open = &rest[start + 2..];
        if let Some(end) = after_open.find("@@") {
            let token = &rest[start..start + 2 + end + 2];
            if let Some((_, value)) = replacements.iter().find(|(key, _)| *key == token) {
                out.push_str(value);
                rest = &after_open[end + 2..];
                continue;
            }
        }
        out.push_str("@@");
        rest = after_open;
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_html_special_characters() {
        assert_eq!(escape("<&>\"'"), "&lt;&amp;&gt;&quot;&#39;");
    }

    #[test]
    fn render_template_prevents_second_order_placeholder_injection() {
        let tpl = "<h1>@@CLIENT_NAME@@</h1><style>@@AUTH_STYLES@@</style>@@HIDDEN_INPUTS@@@@ERROR_BLOCK@@";
        let rendered = render_template(
            tpl,
            &[
                (
                    "@@CLIENT_NAME@@",
                    "@@HIDDEN_INPUTS@@ @@ERROR_BLOCK@@ @@AUTH_STYLES@@",
                ),
                ("@@AUTH_STYLES@@", "body{color:red}"),
                ("@@HIDDEN_INPUTS@@", "<input type=\"hidden\">"),
                ("@@ERROR_BLOCK@@", "<div class=\"error\">err</div>"),
            ],
        );
        assert_eq!(
            rendered,
            "<h1>@@HIDDEN_INPUTS@@ @@ERROR_BLOCK@@ @@AUTH_STYLES@@</h1><style>body{color:red}</style><input type=\"hidden\"><div class=\"error\">err</div>"
        );
    }

    #[test]
    fn render_template_preserves_unknown_double_at_sequences() {
        let tpl = "prefix @@unknown@@ and @@ not closed @@NAME@@!";
        let rendered = render_template(tpl, &[("@@NAME@@", "ok")]);
        assert_eq!(rendered, "prefix @@unknown@@ and @@ not closed ok!");
    }
}
