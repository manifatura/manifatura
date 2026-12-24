//! Render one fixed conversation with the actual transcript styles, without a model or session.

use std::fmt::Write;

use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget};
use serde_json::json;

use super::*;
use crate::ui::theme::{self, Themes};

/// A session that shows each thing the transcript draws its own way.
fn conversation() -> View {
    let mut view = View::new();
    let call = |view: &mut View, name: &str, input: Value, output: &str, is_error: bool| {
        let card = CallCard::new(name, &input);
        let id = view.committed.len().to_string();
        view.finish_tool(&id, card.finish(output, is_error, vec![], None));
    };
    let ran = "Process exited with code 0\nOutput:\n2 passed, 0 failed";
    view.push(Item::User("Keep more sessions in the recent list.".into()));
    view.push(Item::reply(
        "I’ll check where the menu limit is set.",
        true,
        true,
    ));
    let v = &mut view;
    call(
        v,
        "grep",
        json!({"pattern":"RECENT", "path":"src"}),
        "src/menu.rs:4",
        false,
    );
    call(v, "read", json!({"path":"src/session.rs"}), "line", false);
    call(v, "read", json!({"path":"src/menu.rs"}), "line", false);
    call(v, "memento__context", json!({"path":"rho"}), "{}", false);
    v.push(Item::Reasoning {
        text: "The limit is one constant; the menu height follows from it.".into(),
        seconds: Some(4),
    });
    call(
        v,
        "memento__read",
        json!({"path":"rho/menu.md"}),
        r##"{"content":"# Menu\n\nNewest first.","range":{"from":1,"to":3}}"##,
        false,
    );
    call(
        v,
        "exec_command",
        json!({"cmd":"git log --oneline -5"}),
        ran,
        false,
    );
    call(
        v,
        "exec_command",
        json!({"cmd":"cargo test recent"}),
        "Process exited with code 1\nOutput:\nexpected 10 sessions, found 5",
        false,
    );
    call(
        v,
        "apply_patch",
        json!({"input":
            "*** Begin Patch\n*** Update File: src/menu.rs\n // How many sessions the menu lists.\n-const RECENT: usize = 5;\n+const RECENT: usize = 10;\n*** End Patch"}),
        "done",
        false,
    );
    let sed = json!({"cmd":"sed -i '' 's/last 5/last 10/' README.md"});
    let mut card = CallCard::new("exec_command", &sed);
    let record = json!({"call_id":"sed","files":[{"path":"README.md","single_side":false,"hunks":[
        {"old":31,"new":31,"lines":["-The menu shows the last 5 sessions.","+The menu shows the last 10 sessions."]}
    ]}]});
    card.edited(patch::recorded(&record).unwrap().1, false);
    v.finish_tool("sed", card.finish(ran, false, vec![], None));
    call(
        v,
        "exec_command",
        json!({"cmd":"cargo test recent"}),
        ran,
        false,
    );
    call(
        v,
        "exec_command",
        json!({"cmd":"cargo watch -x check"}),
        "Process running with session ID 3\nOutput:\nFinished in 1.2s",
        false,
    );
    v.push(Item::answer(
        "## Recent sessions\n\nThe menu now shows the last `10` sessions.\n\n- Newest first\n- Open `/sessions` to see the full history.",
    ));
    view
}

/// A colour as CSS, with `own` for the terminal's own.
fn shown(color: ratatui::style::Color, own: &str) -> String {
    match color {
        ratatui::style::Color::Reset => own.into(),
        color => color.to_string(),
    }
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
    for name in ["default", "dracula"] {
        let (palette, _) = themes.resolve(Some(name)).unwrap();
        theme::set(palette, name);
        write!(
            html,
            "<section><h2>{name}</h2><pre style='background:{}'>",
            shown(palette.answer, "#0d1117")
        )
        .unwrap();
        // The first run of work opened, and one of its results in it.
        for row in crate::ui::screen::preview(&mut conversation(), 68, &[2, 13]) {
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
                    shown(cell.fg, "#e6edf3"),
                    shown(cell.bg, "#0d1117")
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
