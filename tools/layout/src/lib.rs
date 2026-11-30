//! The crate layout from the style guide, checked by a machine.
//!
//! Every workspace member says what kind of crate it is:
//!
//! ```toml
//! [package.metadata.style]
//! kind = "contract"   # contract | library | impl | fake | ui | assembly | app | tool
//! ```
//!
//! and `cargo xtask layout` fails on anything the layout doesn't allow:
//!
//! 1. **Edges.** Each kind may depend only on the kinds in [`may_depend_on`].
//!    The line that matters most: an implementation is used by assemblies
//!    and nothing else.
//! 2. **Contracts** are `#![no_std]` and `#![forbid(unsafe_code)]`, and their
//!    outside dependencies are on the workspace's `contract-allow` list.
//! 3. **No facades.** A crate doesn't `pub use` another workspace crate.
//!    Whoever needs that crate depends on it, and the manifest says so.
//! 4. **No process-wide instance.** Outside apps, no `static` holding a lock
//!    or a once-cell. A crate is handed what it needs.
//! 5. **Folders**, when the workspace opts in: `foundation/<crate>`,
//!    `features/<area>/<feature>/<crate>`, `apps/<crate>`.
//! 6. **The budget.** `layout-budget.txt` records how many crates each crate
//!    recompiles. A count that goes up fails, until someone records it on
//!    purpose (`cargo xtask layout --record`) and says why.
//!
//! Options, in the workspace's root manifest:
//!
//! ```toml
//! [workspace.metadata.style]
//! contract-allow = ["serde", "thiserror"]   # outside crates a contract may use
//! folders = "features"                        # turn on rule 5
//! ```
//!
//! The rules are pure functions over a small model ([`Crate`]), so they're
//! tested without a workspace.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    process::{Command, ExitCode},
};

use serde_json::Value;

const BUDGET_FILE: &str = "layout-budget.txt";
/// On a line (or the one above) to allow one exception, with the reason after it.
const ALLOW: &str = "layout:allow";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Contract,
    Library,
    Impl,
    Fake,
    Ui,
    Assembly,
    App,
    Tool,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "contract" => Kind::Contract,
            "library" => Kind::Library,
            "impl" => Kind::Impl,
            "fake" => Kind::Fake,
            "ui" => Kind::Ui,
            "assembly" => Kind::Assembly,
            "app" => Kind::App,
            "tool" => Kind::Tool,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Kind::Contract => "contract",
            Kind::Library => "library",
            Kind::Impl => "impl",
            Kind::Fake => "fake",
            Kind::Ui => "ui",
            Kind::Assembly => "assembly",
            Kind::App => "app",
            Kind::Tool => "tool",
        }
    }
}

/// The whole design in one table: what a crate of each kind may depend on.
/// A fake is also allowed from anyone's tests (see [`check`]).
pub fn may_depend_on(kind: Kind) -> &'static [Kind] {
    use Kind::*;
    match kind {
        Contract => &[Contract],
        Library => &[Contract, Library],
        Impl => &[Contract, Library],
        Fake => &[Contract, Library],
        Ui => &[Contract, Library, Ui],
        Assembly => &[Contract, Library, Impl, Fake, Ui],
        App => &[Contract, Library, Ui, Assembly],
        Tool => &[Contract, Library],
    }
}

/// One workspace member, as much of it as the rules need.
#[derive(Debug, Clone, Default)]
pub struct Crate {
    pub name: String,
    pub kind: Option<Kind>,
    /// Its folder, relative to the workspace root.
    pub dir: String,
    /// (dependency, is it a dev-dependency)
    pub workspace_deps: Vec<(String, bool)>,
    /// Normal dependencies from outside the workspace.
    pub external_deps: Vec<String>,
    /// For contracts: does lib.rs carry both attributes?
    pub no_std: bool,
    /// Workspace crates it re-exports, each with where.
    pub reexports: Vec<(String, String)>,
    /// Process-wide instances it holds, each as where.
    pub statics: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub contract_allow: Vec<String>,
    /// Check that each crate is in the folder its kind belongs in.
    pub feature_folders: bool,
}

/// Every way the workspace breaks the layout. Empty means it follows it.
pub fn check(crates: &[Crate], options: &Options) -> Vec<String> {
    let kinds: BTreeMap<&str, Option<Kind>> = crates.iter().map(|c| (c.name.as_str(), c.kind)).collect();
    let mut errors = Vec::new();

    for c in crates {
        let Some(kind) = c.kind else {
            errors.push(format!("{}: no `[package.metadata.style] kind`", c.name));
            continue;
        };
        if kind == Kind::Contract {
            if !c.no_std {
                errors.push(format!("{}: a contract's lib.rs needs `#![no_std]` and `#![forbid(unsafe_code)]`", c.name));
            }
            for ext in &c.external_deps {
                if !options.contract_allow.contains(ext) {
                    errors.push(format!("{}: a contract may not depend on `{ext}` (not in contract-allow)", c.name));
                }
            }
        }
        for (dep, dev) in &c.workspace_deps {
            let Some(Some(dep_kind)) = kinds.get(dep.as_str()).copied() else { continue };
            // A fake is for tests: anyone's but a contract's.
            let test_fake = *dev && dep_kind == Kind::Fake && kind != Kind::Contract;
            if !(may_depend_on(kind).contains(&dep_kind) || test_fake) {
                errors.push(format!("{} ({}) -> {dep} ({}): not allowed. A {} may depend on: {}", c.name, kind.name(), dep_kind.name(), kind.name(), names(may_depend_on(kind))));
            }
        }
        for (other, at) in &c.reexports {
            errors.push(format!("{}: re-exports `{other}` at {at}. Whoever needs `{other}` should depend on it", c.name));
        }
        if !matches!(kind, Kind::App | Kind::Tool) {
            for at in &c.statics {
                errors.push(format!("{}: a process-wide instance at {at}. Hand the crate what it needs, or mark the line `{ALLOW}(static)` with the reason", c.name));
            }
        }
        if options.feature_folders
            && let Some(problem) = folder_problem(kind, &c.dir)
        {
            errors.push(format!("{} ({}) is in {}/: {problem}", c.name, kind.name(), c.dir));
        }
    }
    errors
}

fn names(kinds: &[Kind]) -> String {
    kinds.iter().map(|k| k.name()).collect::<Vec<_>>().join(", ")
}

/// `foundation/<crate>` (contracts only), `features/<area>/<feature>/<crate>`,
/// `apps/<crate>` (apps and assemblies), and tools where they like.
fn folder_problem(kind: Kind, dir: &str) -> Option<&'static str> {
    let parts: Vec<&str> = dir.split('/').collect();
    match (kind, parts.as_slice()) {
        (Kind::Tool, _) => None,
        (Kind::App | Kind::Assembly, ["apps", _]) => None,
        (Kind::App | Kind::Assembly, _) => Some("apps and assemblies live in apps/<crate>"),
        (Kind::Contract, ["foundation", _]) => None,
        (_, ["foundation", ..]) => Some("foundation/ holds contracts only, one folder deep"),
        (_, ["features", _area, _feature, _crate]) => None,
        (_, ["features", ..]) => Some("a feature's crates live in features/<area>/<feature>/<crate>"),
        _ => Some("expected foundation/<crate>, features/<area>/<feature>/<crate> or apps/<crate>"),
    }
}

/// How many other crates recompile when each crate is edited: everything
/// that depends on it, directly or not. Tests don't count.
pub fn rebuilds(crates: &[Crate]) -> BTreeMap<String, BTreeSet<String>> {
    let mut users: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for c in crates {
        for (dep, dev) in &c.workspace_deps {
            if !dev {
                users.entry(dep.as_str()).or_default().push(c.name.as_str());
            }
        }
    }
    crates
        .iter()
        .map(|c| {
            let (mut seen, mut todo) = (BTreeSet::new(), vec![c.name.as_str()]);
            while let Some(next) = todo.pop() {
                for user in users.get(next).into_iter().flatten() {
                    if seen.insert(user.to_string()) {
                        todo.push(user);
                    }
                }
            }
            (c.name.clone(), seen)
        })
        .collect()
}

/// Compare what each crate recompiles now with what was recorded.
pub fn over_budget(now: &BTreeMap<String, BTreeSet<String>>, recorded: &BTreeMap<String, usize>) -> Vec<String> {
    let mut errors = Vec::new();
    for (name, set) in now {
        match recorded.get(name) {
            None => errors.push(format!("{name}: not in {BUDGET_FILE} (it recompiles {}). Record it: `cargo xtask layout --record`", set.len())),
            Some(was) if set.len() > *was => errors.push(format!(
                "{name}: editing it now recompiles {} crates, was {was}: {}. If that's intended, `cargo xtask layout --record` and say why in the commit",
                set.len(),
                set.iter().cloned().collect::<Vec<_>>().join(", ")
            )),
            Some(_) => {}
        }
    }
    errors
}

fn budget_text(now: &BTreeMap<String, BTreeSet<String>>) -> String {
    let mut text = String::from("# How many other crates recompile when each crate is edited.\n# Written by `cargo xtask layout --record`. A number here may only go up on purpose.\n");
    for (name, set) in now {
        text.push_str(&format!("{:>4} {name}\n", set.len()));
    }
    text
}

fn read_budget(text: &str) -> BTreeMap<String, usize> {
    text.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter_map(|line| {
            let (count, name) = line.trim().split_once(' ')?;
            Some((name.trim().to_string(), count.parse().ok()?))
        })
        .collect()
}

// ── reading a real workspace ─────────────────────────────────────────────

/// What a source file does that the layout forbids: `pub use` of another
/// workspace crate, and process-wide instances. Stops at the file's tests.
fn scan(source: &str, file: &str, me: &str, workspace: &BTreeSet<String>, reexports: &mut Vec<(String, String)>, statics: &mut Vec<String>) {
    let mut previous = "";
    for (n, line) in source.lines().enumerate() {
        let code = line.trim();
        if code.starts_with("#[cfg(test)]") {
            break;
        }
        let allowed = |what: &str| line.contains(&format!("{ALLOW}({what})")) || previous.contains(&format!("{ALLOW}({what})"));
        if let Some(path) = code.strip_prefix("pub use ").or_else(|| code.strip_prefix("pub extern crate ")) {
            let first: String = path.trim_start_matches("::").chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            if first != me && workspace.contains(&first) && !allowed("re-export") {
                reexports.push((first, format!("{file}:{}", n + 1)));
            }
        }
        let is_static = code.starts_with("static ") || code.starts_with("pub static ") || code.starts_with("pub(crate) static ");
        if is_static && ["OnceLock", "LazyLock", "OnceCell", "Mutex<", "RwLock<"].iter().any(|holder| code.contains(holder)) && !allowed("static") {
            statics.push(format!("{file}:{}", n + 1));
        }
        previous = line;
    }
}

fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// Read the workspace at `root` through `cargo metadata`.
pub fn load(root: &Path) -> Result<(Vec<Crate>, Options), String> {
    let out = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()))
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(root)
        .output()
        .map_err(|e| format!("running cargo metadata: {e}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    let meta: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    let packages = meta["packages"].as_array().cloned().unwrap_or_default();
    let names: Vec<String> = packages.iter().filter_map(|p| p["name"].as_str().map(String::from)).collect();
    let idents: BTreeSet<String> = names.iter().map(|n| n.replace('-', "_")).collect();
    let style = &meta["metadata"]["style"];
    let options = Options {
        contract_allow: style["contract-allow"].as_array().map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default(),
        feature_folders: style["folders"].as_str() == Some("features"),
    };
    let root = root.canonicalize().map_err(|e| e.to_string())?;

    let crates = packages
        .iter()
        .map(|p| {
            let name = p["name"].as_str().unwrap_or_default().to_string();
            let kind = p["metadata"]["style"]["kind"].as_str().and_then(Kind::parse);
            let (mut workspace_deps, mut external_deps) = (Vec::new(), Vec::new());
            for d in p["dependencies"].as_array().into_iter().flatten() {
                let dep = d["name"].as_str().unwrap_or_default().to_string();
                let dev = d["kind"].as_str() == Some("dev");
                if names.contains(&dep) {
                    workspace_deps.push((dep, dev));
                } else if d["kind"].is_null() {
                    external_deps.push(dep);
                }
            }
            let folder = Path::new(p["manifest_path"].as_str().unwrap_or_default()).parent().unwrap_or(Path::new("")).to_path_buf();
            let dir = folder.strip_prefix(&root).unwrap_or(&folder).to_string_lossy().into_owned();
            let lib = fs::read_to_string(folder.join("src/lib.rs")).unwrap_or_default();
            let no_std = lib.lines().any(|l| l.trim() == "#![no_std]" || l.trim().starts_with("#![cfg_attr(not(") && l.contains("no_std")) && lib.lines().any(|l| l.trim() == "#![forbid(unsafe_code)]");

            let (mut files, mut reexports, mut statics) = (Vec::new(), Vec::new(), Vec::new());
            rust_files(&folder.join("src"), &mut files);
            files.sort();
            for file in files {
                let shown = file.strip_prefix(&root).unwrap_or(&file).to_string_lossy().into_owned();
                scan(&fs::read_to_string(&file).unwrap_or_default(), &shown, &name.replace('-', "_"), &idents, &mut reexports, &mut statics);
            }
            Crate { name, kind, dir, workspace_deps, external_deps, no_std, reexports, statics }
        })
        .collect();
    Ok((crates, options))
}

/// `cargo xtask layout [--record | --rebuilds]`, for an xtask to call.
///
/// - no flag: check everything, including the budget if one is recorded;
/// - `--record`: write what each crate recompiles to `layout-budget.txt`;
/// - `--rebuilds`: print it, widest first.
pub fn main(root: &Path, args: &[String]) -> ExitCode {
    let (crates, options) = match load(root) {
        Ok(loaded) => loaded,
        Err(why) => {
            eprintln!("layout: {why}");
            return ExitCode::FAILURE;
        }
    };
    let now = rebuilds(&crates);
    let budget = root.join(BUDGET_FILE);
    match args.first().map(String::as_str) {
        Some("--record") => {
            if let Err(why) = fs::write(&budget, budget_text(&now)) {
                eprintln!("layout: writing {BUDGET_FILE}: {why}");
                return ExitCode::FAILURE;
            }
            println!("layout: recorded {} crates in {BUDGET_FILE}", now.len());
            return ExitCode::SUCCESS;
        }
        Some("--rebuilds") => {
            let kinds: BTreeMap<&str, &str> = crates.iter().map(|c| (c.name.as_str(), c.kind.map_or("?", Kind::name))).collect();
            let mut rows: Vec<_> = now.iter().collect();
            rows.sort_by_key(|(name, set)| (std::cmp::Reverse(set.len()), name.to_string()));
            for (name, set) in rows {
                println!("{:>4}  {:<9} {name}", set.len(), kinds[name.as_str()]);
            }
            return ExitCode::SUCCESS;
        }
        Some(other) => {
            eprintln!("layout: unknown option {other}. Use: cargo xtask layout [--record | --rebuilds]");
            return ExitCode::from(2);
        }
        None => {}
    }

    let mut errors = check(&crates, &options);
    let recorded = fs::read_to_string(&budget).ok().map(|text| read_budget(&text));
    if let Some(recorded) = &recorded {
        errors.extend(over_budget(&now, recorded));
    }
    if errors.is_empty() {
        let budget = if recorded.is_some() { ", nothing recompiles more than recorded" } else { " (no budget recorded: `cargo xtask layout --record`)" };
        println!("layout: {} crates, every dependency edge allowed{budget}", crates.len());
        ExitCode::SUCCESS
    } else {
        for e in &errors {
            eprintln!("layout: {e}");
        }
        eprintln!("layout: {} problem(s)", errors.len());
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn krate(name: &str, kind: Kind, deps: &[(&str, bool)]) -> Crate {
        Crate { name: name.into(), kind: Some(kind), workspace_deps: deps.iter().map(|(d, dev)| (d.to_string(), *dev)).collect(), no_std: true, ..Crate::default() }
    }

    fn base() -> Vec<Crate> {
        vec![
            krate("transport", Kind::Contract, &[]),
            krate("transport-engine", Kind::Impl, &[("transport", false)]),
            krate("transport-fake", Kind::Fake, &[("transport", false)]),
            krate("transport-bar", Kind::Ui, &[("transport", false)]),
            krate("engine-assembly", Kind::Assembly, &[("transport-engine", false)]),
            krate("app", Kind::App, &[("engine-assembly", false), ("transport-bar", false)]),
        ]
    }

    fn with(extra: Crate) -> Vec<String> {
        let mut crates = base();
        crates.push(extra);
        check(&crates, &Options { contract_allow: vec!["serde".into()], feature_folders: false })
    }

    #[test]
    fn the_intended_layout_passes() {
        assert_eq!(with(krate("edit-engine", Kind::Impl, &[("transport", false), ("transport-fake", true)])), Vec::<String>::new());
    }

    #[test]
    fn only_an_assembly_names_an_implementation() {
        let errors = with(krate("edit-engine", Kind::Impl, &[("transport-engine", false)]));
        assert_eq!(errors, ["edit-engine (impl) -> transport-engine (impl): not allowed. A impl may depend on: contract, library"]);
        // Not from another crate's tests, a screen or an app either.
        assert_eq!(with(krate("edit-engine", Kind::Impl, &[("transport-engine", true)])).len(), 1);
        assert_eq!(with(krate("mixer-view", Kind::Ui, &[("transport-engine", false)])).len(), 1);
        assert_eq!(with(krate("cli", Kind::App, &[("transport-engine", false)])).len(), 1);
    }

    #[test]
    fn a_screen_depends_on_contracts_never_on_the_wiring() {
        assert_eq!(with(krate("mixer-view", Kind::Ui, &[("transport", false), ("transport-bar", false)])), Vec::<String>::new());
        assert_eq!(with(krate("mixer-view", Kind::Ui, &[("engine-assembly", false)])).len(), 1);
    }

    #[test]
    fn fakes_are_for_tests() {
        assert_eq!(with(krate("edit-engine", Kind::Impl, &[("transport-fake", false)])).len(), 1);
        assert_eq!(with(krate("mixer-view", Kind::Ui, &[("transport-fake", true)])), Vec::<String>::new());
    }

    #[test]
    fn a_contract_sees_only_contracts_and_the_allow_list() {
        assert_eq!(with(krate("edit", Kind::Contract, &[("transport-engine", false)])).len(), 1);
        let mut c = krate("edit", Kind::Contract, &[]);
        c.external_deps = vec!["tokio".into(), "serde".into()];
        assert_eq!(with(c), ["edit: a contract may not depend on `tokio` (not in contract-allow)"]);
    }

    #[test]
    fn a_contract_must_be_no_std() {
        let mut c = krate("edit", Kind::Contract, &[]);
        c.no_std = false;
        assert_eq!(with(c).len(), 1);
    }

    #[test]
    fn every_crate_declares_a_kind() {
        let mut c = krate("mystery", Kind::Library, &[]);
        c.kind = None;
        assert_eq!(with(c), ["mystery: no `[package.metadata.style] kind`"]);
    }

    #[test]
    fn a_facade_and_a_process_wide_instance_are_found_in_source() {
        let workspace: BTreeSet<String> = ["daw", "daw_control", "daw_standalone"].iter().map(|s| s.to_string()).collect();
        let (mut reexports, mut statics) = (Vec::new(), Vec::new());
        let source = "pub mod rpc {\n    pub use daw_control::*;\n}\npub use std::sync::Arc;\nstatic DAW_INSTANCE: OnceLock<DawInstance> = OnceLock::new();\n// layout:allow(static) the one clock every test shares\nstatic CLOCK: OnceLock<u64> = OnceLock::new();\n#[cfg(test)]\nmod tests { pub use daw_standalone::Engine; }\n";
        scan(source, "src/lib.rs", "daw", &workspace, &mut reexports, &mut statics);
        assert_eq!(reexports, [("daw_control".to_string(), "src/lib.rs:2".to_string())]);
        assert_eq!(statics, ["src/lib.rs:5"]);

        let mut facade = krate("daw", Kind::Library, &[]);
        (facade.reexports, facade.statics) = (reexports, statics);
        assert_eq!(with(facade).len(), 2);
    }

    #[test]
    fn folders_follow_the_kind_when_the_workspace_asks() {
        let place = |kind, dir: &str| folder_problem(kind, dir).is_none();
        assert!(place(Kind::Contract, "foundation/time"));
        assert!(place(Kind::Impl, "features/dsp/reverb/reverb"));
        assert!(place(Kind::Contract, "features/dsp/reverb/reverb-params"));
        assert!(place(Kind::Library, "features/dsp/shared/dsp-core"));
        assert!(place(Kind::Assembly, "apps/studio-engine") && place(Kind::App, "apps/engine"));
        assert!(place(Kind::Tool, "xtask"));

        assert!(!place(Kind::Impl, "foundation/reverb"), "foundation holds contracts only");
        assert!(!place(Kind::Impl, "features/reverb/reverb"), "a feature sits inside an area");
        assert!(!place(Kind::App, "features/project/timeline/studio"), "apps live in apps/");
        assert!(!place(Kind::Library, "crates/dsp"));
    }

    #[test]
    fn the_budget_fails_only_when_a_count_goes_up() {
        let now = rebuilds(&base());
        assert_eq!(now["transport-engine"].iter().collect::<Vec<_>>(), ["app", "engine-assembly"]);
        assert_eq!(now["transport"].len(), 5);

        let recorded = read_budget(&budget_text(&now));
        assert_eq!(over_budget(&now, &recorded), Vec::<String>::new());

        // A screen starts using the engine's contract-breaking shortcut: one more crate recompiles.
        let mut wider = base();
        wider.push(krate("mixer-view", Kind::Ui, &[("transport", false)]));
        let errors = over_budget(&rebuilds(&wider), &recorded);
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].starts_with("mixer-view: not in layout-budget.txt"));
        assert!(errors[1].starts_with("transport: editing it now recompiles 6 crates, was 5"));
    }
}
