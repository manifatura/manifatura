//! Render one fixed conversation with the actual transcript styles, without a model or session.

use std::fmt::Write;

use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget};
use serde_json::json;

use super::*;
use crate::ui::theme::{self, Themes};

fn conversation() -> Vec<Item> {
    let call = |name: &str, input: Value, output: &str| {
        Arc::new(CallCard::new(name, &input, Verbosity::Normal).finish(output, false, vec![], None))
    };
    vec![
        Item::User("Keep more sessions in the recent list.".into()),
        Item::reply("I’ll check where the menu limit is set.", true, true),
        Item::Explored(vec![
            call("grep", json!({"pattern":"RECENT", "path":"src"}), "match"),
            call("read", json!({"path":"src/session.rs"}), "line"),
            call("read", json!({"path":"src/menu.rs"}), "line"),
        ]),
        Item::Tool(call(
            "exec_command",
            json!({"cmd":"cargo test recent"}),
            "Process exited with code 1\nOutput:\nexpected 10 sessions, found 5",
        )),
        Item::Tool(call(
            "apply_patch",
            json!({"input":
            "*** Begin Patch\n*** Update File: src/menu.rs\n-const RECENT: usize = 5;\n+const RECENT: usize = 10;\n*** End Patch"}),
            "done",
        )),
        Item::Tool(call(
            "exec_command",
            json!({"cmd":"cargo test recent"}),
            "Process exited with code 0\nOutput:\n2 passed, 0 failed",
        )),
        Item::answer(
            "## Recent sessions\n\nThe menu now shows the last `10` sessions.\n\n- Newest first\n- Open `/sessions` to see the full history.",
        ),
    ]
}

#[test]
#[ignore = "run separately because the preview switches the active theme"]
fn preview_bundled_themes() {
    let saved = (theme::theme(), theme::name());
    let themes = Themes::default();
    let mut html = String::from(
        r#"<!doctype html><meta charset="utf-8"><title>rho themes</title>
<style>
body { background:#111317; color:#eee; margin:3vw auto; padding:0 24px; max-width:1370px; font:15px system-ui }
h1 { margin-bottom:0; font-size:28px }
p { margin:6px 0 24px; color:#b7bfcc }
h2 { font-size:16px; font-weight:500; text-transform:capitalize }
main { display:grid; grid-template-columns:repeat(auto-fit,minmax(min(100%,616px),1fr)); gap:24px }
section { min-width:0 }
pre { margin:0; padding:14px 16px 28px; overflow:auto; border-radius:10px; font:14px/1.5 Menlo,monospace }
</style><h1>rho themes</h1><p>Sample transcript · 68 columns · Switch with /theme &lt;name&gt;</p><main>"#,
    );
    for name in ["charcoal", "dark", "dracula", "light"] {
        let (palette, _) = themes.resolve(Some(name)).unwrap();
        theme::set(palette, name);
        write!(
            html,
            "<section><h2>{name}</h2><pre style='background:{}'>",
            palette.answer
        )
        .unwrap();
        let items = conversation();
        for row in items
            .iter()
            .enumerate()
            .flat_map(|(i, item)| item.transcript_rows(items[..i].last(), 68, false))
        {
            let area = Rect::new(0, 0, 68, 1);
            let mut buffer = Buffer::empty(area);
            buffer.set_style(area, palette.base());
            row.line.render(area, &mut buffer);
            for run in buffer.content.chunk_by(|a, b| a.style() == b.style()) {
                let cell = &run[0];
                let bold = if cell.modifier.contains(Modifier::BOLD) {
                    "font-weight:bold;"
                } else {
                    ""
                };
                let link = if cell.modifier.contains(Modifier::UNDERLINED) {
                    "text-decoration:underline;"
                } else {
                    ""
                };
                let words = run
                    .iter()
                    .map(|c| c.symbol())
                    .collect::<String>()
                    .replace('&', "&amp;")
                    .replace('<', "&lt;");
                write!(
                    html,
                    "<span style='color:{};background:{};{bold}{link}'>{words}</span>",
                    cell.fg, cell.bg
                )
                .unwrap();
            }
            html.push('\n');
        }
        html.push_str("</pre></section>");
    }
    theme::set(saved.0, &saved.1);
    let path = std::env::temp_dir().join(format!("rho-themes-{}.html", manifatura::new_id()));
    std::fs::write(&path, html + "</main>").unwrap();
    println!("{}", path.display());
}
