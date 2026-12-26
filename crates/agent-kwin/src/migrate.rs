//! Help for files written for kwin-mcp 0.12: the `migrate` skill, and the search for old names.

use std::collections::{BTreeMap, HashSet};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::{env, fs};

use regex::Regex;
use rmcp::model::{Skill, SkillFrontmatter, SkillResource, SkillResources};
use serde_json::{Value, json};

use crate::schema::{self, REMOVED_ARGUMENTS, REMOVED_TOOLS};

pub const GUIDE: &str = include_str!("skills/migrate/SKILL.md");
pub const SKILL_URI: &str = "skill://migrate/SKILL.md";

/// The entry of `skills/list`. Its frontmatter must equal the one in the file.
pub fn skill() -> Skill {
    let field = |name: &str| {
        let line = GUIDE.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(": "));
        line.expect("the guide has this field")
    };
    let file = SkillResource::from_bytes(SKILL_URI, GUIDE.as_bytes());
    let frontmatter = SkillFrontmatter::new(field("name"), field("description"));
    Skill::new(SKILL_URI, frontmatter, SkillResources::Files(vec![file]))
}

// -- Where to search -----------------------------------------------------------------------

/// What the user writes, below the directory of each client. The rest of these directories
/// holds transcripts, caches and installed plugins.
const CLAUDE: &[&str] =
    &["CLAUDE.md", "settings.json", "settings.local.json", "skills", "commands", "agents", "rules"];
const CODEX: &[&str] =
    &["AGENTS.md", "AGENTS.override.md", "config.toml", "skills", "prompts", "agents", "rules"];
const AGENTS: &[&str] = &["skills", "rules", "agents", "workflows", "mcp_config.json"];
const GEMINI: &[&str] = &[
    "GEMINI.md",
    "AGENTS.md",
    "settings.json",
    "skills",
    "commands",
    "config/AGENTS.md",
    "config/GEMINI.md",
    "config/mcp_config.json",
    "config/skills",
    "config/rules",
    "config/agents",
];
const OPENCODE: &[&str] = &[
    "AGENTS.md",
    "opencode.json",
    "opencode.jsonc",
    "skill",
    "skills",
    "command",
    "commands",
    "agent",
    "agents",
];
const PROJECT: &[&str] = &[
    "CLAUDE.md",
    "CLAUDE.local.md",
    "AGENTS.md",
    "AGENTS.override.md",
    "GEMINI.md",
    ".mcp.json",
    "opencode.json",
    "opencode.jsonc",
    ".github/copilot-instructions.md",
];

const SKIPPED: &[&str] = &[".git", "node_modules"];
const MAX_FILE_BYTES: u64 = 1 << 20;

fn known_paths(project: &Path, home: Option<&Path>) -> Vec<PathBuf> {
    let directory = |variable: &str| env::var_os(variable).filter(|v| !v.is_empty());
    let mut roots = vec![
        (project.to_owned(), PROJECT),
        (project.join(".claude"), CLAUDE),
        (project.join(".codex"), CODEX),
        (project.join(".agents"), AGENTS),
        (project.join(".gemini"), GEMINI),
        (project.join(".opencode"), OPENCODE),
    ];
    if let Some(home) = home {
        let or_home = |variable: &str, name: &str| {
            directory(variable).map_or_else(|| home.join(name), PathBuf::from)
        };
        roots.extend([
            (or_home("CLAUDE_CONFIG_DIR", ".claude"), CLAUDE),
            (or_home("CODEX_HOME", ".codex"), CODEX),
            (home.join(".agents"), AGENTS),
            (home.join(".gemini"), GEMINI),
            (or_home("XDG_CONFIG_HOME", ".config").join("opencode"), OPENCODE),
        ]);
    }
    roots.iter().flat_map(|(root, names)| names.iter().map(|name| root.join(name))).collect()
}

/// Search the files of the known clients that mention kwin.
pub fn search_known() -> Result<Report, String> {
    let project = env::current_dir()
        .map_err(|error| format!("cannot read the current directory: {error}"))?;
    let home = env::home_dir().filter(|home| !home.as_os_str().is_empty());
    let mut report = Report::default();
    let mut seen = HashSet::new();
    for path in known_paths(&project, home.as_deref()) {
        if path.exists() {
            report.visit(&path, true, &mut seen);
        }
    }
    Ok(report)
}

/// Search every text file in `paths`.
pub fn search(paths: &[PathBuf]) -> Result<Report, String> {
    let mut report = Report::default();
    let mut seen = HashSet::new();
    for path in paths {
        fs::metadata(path).map_err(|error| format!("{}: {error}", path.display()))?;
        report.visit(path, false, &mut seen);
    }
    Ok(report)
}

// -- Report --------------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
struct Finding {
    line: usize,
    name: String,
    replacement: String,
}

#[derive(Debug, Default)]
pub struct Report {
    files: usize,
    findings: BTreeMap<PathBuf, Vec<Finding>>,
    pub warnings: Vec<String>,
}

impl Report {
    /// `seen` holds real paths: clients share skills through links, which can also form a loop.
    fn visit(&mut self, path: &Path, must_mention: bool, seen: &mut HashSet<PathBuf>) {
        if let Err(error) = self.try_visit(path, must_mention, seen) {
            self.warnings.push(format!("{}: {error}", path.display()));
        }
    }

    fn try_visit(
        &mut self,
        path: &Path,
        must_mention: bool,
        seen: &mut HashSet<PathBuf>,
    ) -> std::io::Result<()> {
        let metadata = fs::metadata(path)?;
        if !seen.insert(fs::canonicalize(path)?) {
            return Ok(());
        }
        if metadata.is_dir() {
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                if !SKIPPED.iter().any(|name| entry.file_name() == *name) {
                    self.visit(&entry.path(), must_mention, seen);
                }
            }
            return Ok(());
        }
        if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
            return Ok(());
        }
        let Ok(text) = String::from_utf8(fs::read(path)?) else { return Ok(()) };
        self.files += 1;
        let mentions = |text: &str| text.to_ascii_lowercase().contains("kwin");
        if must_mention && !mentions(&text) && !mentions(&path.to_string_lossy()) {
            return Ok(());
        }
        let findings = old_names(&text);
        if !findings.is_empty() {
            self.findings.insert(path.to_owned(), findings);
        }
        Ok(())
    }

    pub fn text(&self) -> String {
        if self.findings.is_empty() {
            return format!("No names of kwin-mcp 0.12 found (files searched: {}).", self.files);
        }
        let mut text = String::new();
        for (path, findings) in &self.findings {
            let _ = writeln!(text, "{}", path.display());
            for Finding { line, name, replacement } in findings {
                let _ = writeln!(text, "  {line}: {name} -> {replacement}");
            }
            text.push('\n');
        }
        let names: usize = self.findings.values().map(Vec::len).sum();
        let _ = write!(
            text,
            "Old names: {names}, in files: {} (files searched: {}). No file was changed.\n\
             Ask your agent to update them, with the guide of 'agent-kwin migrate --guide'.",
            self.findings.len(),
            self.files,
        );
        text
    }

    pub fn structured(&self) -> Value {
        let findings: Vec<Value> = self
            .findings
            .iter()
            .flat_map(|(path, findings)| {
                findings.iter().map(move |Finding { line, name, replacement }| {
                    let path = path.to_string_lossy();
                    json!({ "path": path, "line": line, "name": name, "replacement": replacement })
                })
            })
            .collect();
        json!({ "files_searched": self.files, "findings": findings, "warnings": self.warnings })
    }
}

// -- Old names -----------------------------------------------------------------------------

/// Removed arguments that can only mean 0.12: compound words that 1.0 uses nowhere.
static OLD_ARGUMENTS: LazyLock<BTreeMap<&str, String>> = LazyLock::new(|| {
    let current: String = schema::tools()
        .iter()
        .map(|tool| format!("{}{}", json!(tool.input_schema), json!(tool.output_schema)))
        .collect();
    let mut arguments: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (_, keys, remedy) in REMOVED_ARGUMENTS {
        for key in *keys {
            if key.contains('_') && !current.contains(&format!("\"{key}\"")) {
                let remedies = arguments.entry(key).or_default();
                if !remedies.contains(remedy) {
                    remedies.push(remedy);
                }
            }
        }
    }
    arguments.into_iter().map(|(key, remedies)| (key, remedies.join(" Or: "))).collect()
});

fn old_names(text: &str) -> Vec<Finding> {
    // A hyphen joins words, as in the flag --screenshot-images and in mcp__kwin-mcp__NAME.
    static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new("[A-Za-z0-9_-]+").expect("valid"));
    let mut findings = Vec::new();
    for (index, line) in text.lines().enumerate() {
        for word in WORD.find_iter(line) {
            let (before, after) = (&line[..word.start()], &line[word.end()..]);
            if let Some(replacement) = replacement(word.as_str(), before, after) {
                let name = word.as_str().to_owned();
                let finding = Finding { line: index + 1, name, replacement: replacement.into() };
                if !findings.contains(&finding) {
                    findings.push(finding);
                }
            }
        }
    }
    findings
}

fn replacement(word: &str, before: &str, after: &str) -> Option<&'static str> {
    if word == "kwin_mcp" {
        let module = ["-m ", "import ", "from "].iter().any(|text| before.ends_with(text));
        return module.then_some("the kwin-mcp command");
    }
    if after.strip_prefix('.').is_some_and(|rest| rest.starts_with(char::is_alphanumeric)) {
        return None; // A file name such as spoken_name.rs.
    }
    for (name, replacement) in REMOVED_TOOLS {
        let Some(prefix) = word.strip_suffix(name) else { continue };
        let is_tool = if !prefix.is_empty() {
            // The prefix of a client: mcp__kwin-mcp__NAME or kwin-mcp_NAME.
            prefix.contains("kwin") && prefix.ends_with('_')
        } else if name.contains('_') {
            true
        } else {
            // An ordinary word: a tool only where it is quoted or called.
            let quoted = |quote| before.ends_with(quote) && after.starts_with(quote);
            after.starts_with('(') || ['`', '"', '\''].into_iter().any(quoted)
        };
        if is_tool {
            return Some(replacement);
        }
    }
    OLD_ARGUMENTS.get(word).map(String::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(text: &str) -> Vec<String> {
        old_names(text).into_iter().map(|finding| finding.name).collect()
    }

    #[test]
    fn the_skill_entry_is_valid() {
        let skill = skill();
        skill.validate().unwrap();
        assert_eq!(skill.name(), "migrate");
        let header = GUIDE.strip_prefix("---\n").unwrap().split_once("\n---\n").unwrap().0;
        assert_eq!(header.lines().count(), 2, "the entry must have every field of the file");
    }

    #[test]
    fn finds_tools_as_every_client_writes_them() {
        for word in [
            "mouse_click",
            "mcp__kwin-mcp__mouse_click",
            "mcp__kwin_mcp__mouse_click",
            "kwin-mcp_mouse_click",
            "mcp_kwin-mcp_mouse_click",
            "mcp__kwin-mcp__screenshot",
        ] {
            assert_eq!(names(&format!("allow {word}, then {word}.")), [word]);
        }
        let found = old_names("a\n`mouse_click(x=1)`");
        assert_eq!(found[0].line, 2);
        assert_eq!(found[0].replacement, "pointer_click(target={x,y}, ...)");
    }

    #[test]
    fn leaves_other_words_alone() {
        for text in [
            "Take a screenshot of the window.",
            "--screenshot-images",
            "mcp__playwright__screenshot",
            "my_mouse_click",
            "mouse_click_count",
            "spoken_name.rs and screenshot.png",
            "keyboard_type and window_id and timeout_ms",
            "[mcp_servers.kwin_mcp]",
        ] {
            assert_eq!(names(text), [""; 0], "{text}");
        }
        assert_eq!(names("`screenshot`, screenshot() and \"screenshot\""), ["screenshot"]);
        assert_eq!(names("python -m kwin_mcp"), ["kwin_mcp"]);
    }

    #[test]
    fn finds_arguments_that_only_the_old_tools_had() {
        assert_eq!(
            names("keyboard_type(text, screenshot_after_ms=[0], app_command='x')"),
            ["screenshot_after_ms", "app_command"]
        );
    }

    #[test]
    fn every_name_in_the_guide_is_a_current_or_a_removed_one() {
        for (name, _) in REMOVED_TOOLS {
            assert!(GUIDE.contains(&format!("| `{name}`")), "{name}");
        }
    }

    #[test]
    fn searches_links_once_and_only_text_that_mentions_kwin() {
        let root = tempfile::tempdir().unwrap();
        let skill = root.path().join("skills/kde");
        fs::create_dir_all(skill.join("node_modules")).unwrap();
        fs::write(skill.join("SKILL.md"), "kwin-mcp: mouse_click").unwrap();
        fs::write(skill.join("other.md"), "mouse_click").unwrap();
        fs::write(skill.join("binary"), b"kwin mouse_click \xff").unwrap();
        fs::write(skill.join("node_modules/a.md"), "kwin mouse_click").unwrap();
        std::os::unix::fs::symlink(root.path(), skill.join("loop")).unwrap();

        let mut report = Report::default();
        report.visit(root.path(), true, &mut HashSet::new());
        assert_eq!(report.findings.keys().collect::<Vec<_>>(), [&skill.join("SKILL.md")]);
        assert_eq!((report.files, report.warnings.len()), (2, 0));

        let report = search(&[root.path().to_owned()]).unwrap();
        assert_eq!(report.findings.len(), 2);
        assert!(search(&[root.path().join("missing")]).is_err());
    }
}
