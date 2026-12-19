//! `manifatura-skills` against an in-memory env: where skills are found, which wins, what the model
//! is given, and that compaction keeps them.

use std::collections::BTreeMap;
use std::path::Path;

use manifatura_core::*;
use manifatura_kit::compaction;
use manifatura_kit::context::SystemPrompt;
use manifatura_skills::{SKILL_TOOL, Skill, SkillSet, Skills, Source, SystemPromptExt, Visibility};
use manifatura_testing::{MemoryEnv, ScriptedProvider};
use serde_json::json;

/// An env with `entries` by absolute path; a path ending in `/` is an empty directory.
fn mem_env(cwd: &str, entries: &[(&str, &str)]) -> MemoryEnv {
    entries.iter().fold(MemoryEnv::new(cwd), |env, (p, text)| {
        match p.strip_suffix('/') {
            Some(dir) => env.dir(dir),
            None => env.file(p, *text),
        }
    })
}

fn skill_md(name: &str, description: &str, body: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n{body}\n")
}

fn builtin(name: &str, description: &str) -> Skill {
    Skill::parse(&skill_md(name, description, "Built in.")).unwrap()
}

#[tokio::test]
async fn project_skills_hide_user_and_builtin_ones_and_deeper_dirs_win() {
    let env = mem_env(
        "/r/app",
        &[
            ("/r/.git/", ""),
            (
                "/home/.agents/skills/tour/SKILL.md",
                &skill_md("tour", "User tour.", "u"),
            ),
            (
                "/home/.agents/skills/notes/SKILL.md",
                &skill_md("notes", "User notes.", "n"),
            ),
            (
                "/r/.agents/skills/tour/SKILL.md",
                &skill_md("tour", "Root tour.", "r"),
            ),
            (
                "/r/app/.agents/skills/tour/SKILL.md",
                &skill_md("tour", "App tour.", "a"),
            ),
            ("/r/app/.agents/skills/empty/", ""),
            (
                "/elsewhere/.agents/skills/x/SKILL.md",
                &skill_md("x", "Not searched.", ""),
            ),
        ],
    );
    let set = Skills::agents("/home")
        .builtin(builtin("tour", "Built-in tour."))
        .builtin(builtin("plan", "Built-in plan."))
        .load(&env)
        .await;
    assert_eq!(set.names(), ["notes", "plan", "tour"]);
    let tour = set.get("tour").unwrap();
    assert_eq!(
        (tour.description.as_str(), tour.source),
        ("App tour.", Source::Project)
    );
    assert_eq!(
        tour.path().unwrap(),
        Path::new("/r/app/.agents/skills/tour/SKILL.md")
    );
    assert_eq!(set.get("plan").unwrap().source, Source::Builtin);
    assert_eq!(set.get("notes").unwrap().source, Source::User);
    // Each of the three hidden tours is reported.
    assert_eq!(
        set.warnings()
            .iter()
            .filter(|w| w.contains("hides"))
            .count(),
        3,
        "{:?}",
        set.warnings()
    );
}

#[tokio::test]
async fn broken_skills_are_skipped_and_odd_names_loaded_with_a_warning() {
    let env = mem_env(
        "/p",
        &[
            ("/p/s/good/SKILL.md", &skill_md("good", "Fine.", "")),
            ("/p/s/nodesc/SKILL.md", "---\nname: nodesc\n---\nbody"),
            (
                "/p/s/bad-yaml/SKILL.md",
                "---\nname: [unclosed\ndescription: d\n---\n",
            ),
            (
                "/p/s/renamed/SKILL.md",
                &skill_md("other-name", "Mismatched.", ""),
            ),
            ("/p/s/.hidden/SKILL.md", &skill_md("hidden", "Hidden.", "")),
            ("/p/s/README.md", "not a skill"),
        ],
    );
    let set = Skills::new().dir("s").load(&env).await;
    assert_eq!(set.names(), ["good", "other-name"]);
    let warnings = set.warnings().join("\n");
    assert!(
        warnings.contains("nodesc/SKILL.md: the frontmatter has no description"),
        "{warnings}"
    );
    assert!(
        warnings.contains("bad-yaml/SKILL.md: could not read the frontmatter"),
        "{warnings}"
    );
    assert!(
        warnings.contains("does not match the directory \"renamed\""),
        "{warnings}"
    );
}

#[tokio::test]
async fn activation_gives_the_body_the_directory_and_the_other_files() {
    let env = mem_env(
        "/p",
        &[
            (
                "/p/.rustling/skills/pdf/SKILL.md",
                &skill_md("pdf", "PDFs.", "# PDF\n\nSee references/forms.md."),
            ),
            ("/p/.rustling/skills/pdf/references/forms.md", "forms"),
            ("/p/.rustling/skills/pdf/scripts/fill.py", ""),
            ("/p/.rustling/skills/pdf/scripts/deep/x.py", ""),
        ],
    );
    let set = Skills::new()
        .project(".rustling/skills")
        .builtin(builtin("tour", "Tour."))
        .load(&env)
        .await;
    let text = set.activation("pdf", &env).await.unwrap();
    assert_eq!(
        text,
        "<skill_content name=\"pdf\">\n# PDF\n\nSee references/forms.md.\n\nSkill directory: \
         /p/.rustling/skills/pdf\nRelative paths in this skill are relative to the skill \
         directory.\n<skill_resources>\n<file>references/forms.md</file>\n\
         <file>scripts/fill.py</file>\n</skill_resources>\n</skill_content>"
    );
    assert_eq!(
        set.activation("tour", &env).await.unwrap(),
        "<skill_content name=\"tour\">\nBuilt in.\n</skill_content>"
    );
    assert_eq!(set.activation("nope", &env).await, None);
}

#[tokio::test]
async fn the_tool_offers_only_known_names_and_the_prompt_lists_them() {
    let set = SkillSet::of([
        builtin("tour", "Explain\n  a codebase."),
        builtin("plan", "Plan."),
    ]);
    let tool = set.tool().unwrap();
    assert_eq!(tool.name(), SKILL_TOOL);
    assert_eq!(
        tool.spec().input_schema["properties"]["name"]["enum"],
        json!(["plan", "tour"])
    );
    let cx = ToolCx::detached("1");
    let ok = tool
        .call(json!({"name": "tour"}), cx.clone())
        .await
        .unwrap();
    assert!(!ok.is_error && ok.output.contains("Built in."), "{ok:?}");
    let missing = tool.call(json!({"name": "x"}), cx).await.unwrap();
    assert!(
        missing.is_error && missing.output.contains("plan, tour"),
        "{missing:?}"
    );

    let prompt = SystemPrompt::new("Base.")
        .tools(&[tool])
        .skills(&set)
        .section("Extra.")
        .build();
    assert_eq!(
        prompt,
        "Base.\n\nGuidelines:\n- Load a skill with `skill` before you start when the task \
         clearly is what it does: its description names the kind of work you are asked for, not \
         just the same subject. A skill the user names always applies. A loaded skill stays in \
         force for the rest of the conversation: do not load it again. When no skill fits, work \
         without one.\n\n# Skills\n\nLoad these with the skill tool:\n\n- plan: Plan.\n- \
         tour: Explain a codebase.\n\nExtra.\n"
    );
    assert_eq!(
        SystemPrompt::new("Base.")
            .skills(&SkillSet::default())
            .build(),
        "Base.\n"
    );
}

#[tokio::test]
async fn visibility_decides_what_the_model_and_the_user_see() {
    let set = SkillSet::of([
        builtin("a", "All of it."),
        builtin("b", "Name only."),
        builtin("c", "The user's."),
        builtin("d", "Hidden."),
    ])
    .with_visibility(BTreeMap::from([
        ("b".to_string(), Visibility::NameOnly),
        ("c".to_string(), Visibility::UserOnly),
        ("d".to_string(), Visibility::Off),
    ]));
    assert_eq!(
        set.section(),
        "# Skills\n\nLoad these with the skill tool:\n\n- a: All of it.\n- b\n"
    );
    let tool = set.tool().unwrap();
    assert_eq!(
        tool.spec().input_schema["properties"]["name"]["enum"],
        json!(["a", "b"])
    );
    let refused = tool
        .call(json!({"name": "c"}), ToolCx::detached("1"))
        .await
        .unwrap();
    assert!(
        refused.is_error && refused.output.contains("the skills are: a, b"),
        "{refused:?}"
    );
    let user: Vec<&str> = set.for_user().map(|s| s.name.as_str()).collect();
    assert_eq!(user, ["a", "b", "c"]);
    assert_eq!(Visibility::Off.next(), Visibility::On);
    assert!(SkillSet::catalog_tokens(set.get("a").unwrap()) > 0);
    // Nothing the model may load: no tool, no section.
    let hidden = SkillSet::of([builtin("a", "x")])
        .with_visibility(BTreeMap::from([("a".to_string(), Visibility::UserOnly)]));
    assert!(hidden.tool().is_none() && hidden.section().is_empty());
}

#[tokio::test]
async fn trimming_keeps_skill_instructions_whole() {
    let long = "z".repeat(3_000);
    let set = SkillSet::of([Skill::parse(&skill_md("big", "Big.", &long)).unwrap()]);
    let big = Tool::new("big", "Returns a lot.").run_json(json!({"type":"object"}), |_, _| async {
        Ok("y".repeat(3_000))
    });
    let p = ScriptedProvider::new()
        .call(SKILL_TOOL, json!({"name": "big"}))
        .call("big", json!({}))
        .call("big", json!({}))
        .text("done");
    let rt = Runtime::builder().provider(p.clone()).build();
    let agent = Agent::new("x")
        .tools(set.tool())
        .tool(big)
        .hooks(compaction::trim_results(500, 600));
    let s = rt.session(&agent, SessionId::new());
    s.prompt("go").await.unwrap().wait().await.unwrap();
    let outputs: Vec<String> = p
        .requests()
        .last()
        .unwrap()
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|c| match c {
            Content::ToolResult { output, .. } => Some(output.clone()),
            _ => None,
        })
        .collect();
    assert!(outputs[0].contains(&long), "the skill was trimmed");
    assert!(
        outputs[1].contains("[tool output trimmed"),
        "{}",
        &outputs[1][..100]
    );
}

/// The skill tool's outputs in the last request, in order.
fn skill_outputs(p: &ScriptedProvider) -> Vec<String> {
    p.requests()
        .last()
        .unwrap()
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|c| match c {
            Content::ToolResult { output, .. } => Some(output.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn a_loaded_skill_is_not_loaded_again_until_a_compaction() {
    let set = SkillSet::of([
        builtin("tour", "Explain a codebase."),
        builtin("plan", "Plan."),
    ]);
    let p = ScriptedProvider::new()
        .call(SKILL_TOOL, json!({"name": "tour"}))
        .call(SKILL_TOOL, json!({"name": "tour"}))
        .call(SKILL_TOOL, json!({"name": "plan"}))
        .text("done");
    let rt = Runtime::builder().provider(p.clone()).build();
    let agent = Agent::new("x")
        .tools(set.tool())
        .hooks(set.hooks())
        // Compacting with a fixed summary needs no model.
        .on(|_: hook::BeforeCompact, _| async {
            hook::CompactDecision::Summary("earlier work".into())
        });
    let s = rt.session(&agent, SessionId::new());
    s.prompt("go").await.unwrap().wait().await.unwrap();
    let outputs = skill_outputs(&p);
    assert!(outputs[0].contains("Built in."), "{}", outputs[0]);
    assert!(
        outputs[1].contains("already loaded") && !outputs[1].contains("Built in."),
        "{}",
        outputs[1]
    );
    assert!(
        outputs[2].contains("Built in."),
        "another skill loads: {}",
        outputs[2]
    );
    assert_eq!(
        s.state::<bool>("skills.loaded.tour").await.unwrap(),
        Some(true)
    );

    struct Never;
    #[async_trait]
    impl Compactor for Never {
        fn keep_recent_tokens(&self, _context: u64) -> u64 {
            0
        }
        async fn summarize(
            &self,
            _: &CompactPlan,
            _: &CompactCx,
        ) -> Result<String, manifatura_core::CompactionError> {
            Err(manifatura_core::CompactionError::Compactor(
                "not called".into(),
            ))
        }
    }
    s.compact(std::sync::Arc::new(Never), None).await.unwrap();
    assert_eq!(s.state::<bool>("skills.loaded.tour").await.unwrap(), None);

    // The provider's clones share one script.
    let _ = p
        .clone()
        .call(SKILL_TOOL, json!({"name": "tour"}))
        .text("done again");
    s.prompt("again").await.unwrap().wait().await.unwrap();
    let after = skill_outputs(&p);
    assert!(
        after.last().unwrap().contains("Built in."),
        "after a compaction it loads in full: {}",
        after.last().unwrap()
    );
}

#[tokio::test]
async fn without_the_hooks_every_call_loads_the_skill() {
    let set = SkillSet::of([builtin("tour", "Explain a codebase.")]);
    let p = ScriptedProvider::new()
        .call(SKILL_TOOL, json!({"name": "tour"}))
        .call(SKILL_TOOL, json!({"name": "tour"}))
        .text("done");
    let rt = Runtime::builder().provider(p.clone()).build();
    let s = rt.session(&Agent::new("x").tools(set.tool()), SessionId::new());
    s.prompt("go").await.unwrap().wait().await.unwrap();
    assert!(skill_outputs(&p).iter().all(|o| o.contains("Built in.")));
    // The tool keeps no state of its own.
    assert_eq!(s.state::<bool>("skills.loaded.tour").await.unwrap(), None);
}
