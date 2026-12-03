use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::Arc;

use ansi_manifest::parse_agent;
use ansi_ninep::Client;

use super::{MountedSkill, SkillFile, SkillNode, SkillsDirectory};
use crate::services::namespace::Namespace;
use crate::skills::{collect_mounted_skills, discover_skills};

fn sample_skill(name: &str, description: &str, body: &str) -> MountedSkill {
    let mut refs = SkillNode::default();
    refs.files.insert(
        "guide.md".to_owned(),
        SkillFile::Regular(Arc::from(b"Reference guide.\n".as_slice())),
    );
    let mut scripts = SkillNode::default();
    scripts.files.insert(
        "check.sh".to_owned(),
        SkillFile::Executable(Arc::from(b"#!/bin/sh\necho ok\n".as_slice())),
    );
    let mut root = SkillNode::default();
    root.files.insert(
        "SKILL.md".to_owned(),
        SkillFile::Regular(Arc::from(body.as_bytes())),
    );
    root.dirs.insert("references".to_owned(), refs);
    root.dirs.insert("scripts".to_owned(), scripts);
    MountedSkill {
        name: name.to_owned(),
        description: description.to_owned(),
        root,
    }
}

#[test]
fn skills_mount_serves_help_nested_files_modes_and_updates_dynamically() {
    let temp = tempfile::tempdir_in("/tmp").unwrap();
    let namespace = Namespace::shared(&temp.path().join("skills.sqlite")).unwrap();

    let binding_a = namespace.binding("session-a").unwrap();
    let binding_b = namespace.binding("session-b").unwrap();

    let mut client_a = Client::connect(namespace.server.socket(), &binding_a).unwrap();
    let mut client_b = Client::connect(namespace.server.socket(), &binding_b).unwrap();

    // Fresh actor starts with an empty /skills index and exact stat size.
    assert_eq!(client_a.list("skills").unwrap(), ["help"]);
    let empty_help = client_a.read("skills/help").unwrap();
    assert_eq!(
        String::from_utf8(empty_help.clone()).unwrap(),
        "No skills are mounted for this session.\n"
    );
    assert_eq!(
        client_a.size("skills/help").unwrap(),
        empty_help.len() as u64
    );
    assert!(client_a.read("skills/rust-style/SKILL.md").is_err());

    // Configure two skills on session A; session B must remain isolated.
    namespace
        .configure_skills(
            "session-a",
            vec![
                sample_skill("rust-style", "Rust conventions.", "Use clippy.\n"),
                sample_skill("sql-review", "SQL guidelines.", "Check indexes.\n"),
            ],
        )
        .unwrap();

    assert_eq!(
        client_a.list("skills").unwrap(),
        ["help", "rust-style", "sql-review"]
    );
    assert_eq!(client_b.list("skills").unwrap(), ["help"]);
    assert!(client_b.read("skills/rust-style/SKILL.md").is_err());

    let help = String::from_utf8(client_a.read("skills/help").unwrap()).unwrap();
    assert!(
        help.contains("- rust-style: Rust conventions. (/skills/rust-style/SKILL.md)"),
        "{help}"
    );
    assert!(
        help.contains("- sql-review: SQL guidelines. (/skills/sql-review/SKILL.md)"),
        "{help}"
    );

    assert_eq!(
        client_a.list("skills/rust-style").unwrap(),
        ["references", "scripts", "SKILL.md"]
    );
    assert_eq!(
        client_a.read("skills/rust-style/SKILL.md").unwrap(),
        b"Use clippy.\n"
    );
    assert_eq!(
        client_a
            .read("skills/rust-style/references/guide.md")
            .unwrap(),
        b"Reference guide.\n"
    );
    assert_eq!(
        client_a.read("skills/rust-style/scripts/check.sh").unwrap(),
        b"#!/bin/sh\necho ok\n"
    );

    // Regular files are 0o444 with exact st_size, executables are 0o555 with exact st_size,
    // and writes are refused.
    assert_eq!(
        client_a.mode("skills/rust-style/SKILL.md").unwrap() & 0o777,
        0o444
    );
    assert_eq!(
        client_a.size("skills/rust-style/SKILL.md").unwrap(),
        b"Use clippy.\n".len() as u64
    );
    assert_eq!(
        client_a
            .size("skills/rust-style/references/guide.md")
            .unwrap(),
        b"Reference guide.\n".len() as u64
    );
    assert_eq!(client_a.size("skills/help").unwrap(), help.len() as u64);
    assert_eq!(
        client_a.mode("skills/rust-style/scripts/check.sh").unwrap() & 0o777,
        0o555
    );
    assert_eq!(
        client_a.size("skills/rust-style/scripts/check.sh").unwrap(),
        b"#!/bin/sh\necho ok\n".len() as u64
    );
    assert!(
        client_a
            .write("skills/rust-style/SKILL.md", b"tamper")
            .is_err()
    );
    assert!(client_a.write("skills/help", b"tamper").is_err());

    // Replacing skills on a subsequent turn removes stale entries immediately.
    namespace
        .configure_skills(
            "session-a",
            vec![sample_skill("sql-review", "Updated SQL.", "Use EXPLAIN.\n")],
        )
        .unwrap();

    assert_eq!(client_a.list("skills").unwrap(), ["help", "sql-review"]);
    assert!(client_a.read("skills/rust-style/SKILL.md").is_err());
    assert!(
        client_a
            .read("skills/rust-style/references/guide.md")
            .is_err()
    );
    assert_eq!(
        client_a.read("skills/sql-review/SKILL.md").unwrap(),
        b"Use EXPLAIN.\n"
    );

    // Clearing skills restores the empty help message.
    namespace.configure_skills("session-a", Vec::new()).unwrap();
    assert_eq!(client_a.list("skills").unwrap(), ["help"]);
    assert!(client_a.read("skills/sql-review/SKILL.md").is_err());
    assert_eq!(
        String::from_utf8(client_a.read("skills/help").unwrap()).unwrap(),
        "No skills are mounted for this session.\n"
    );
}

#[test]
fn skills_directory_rejects_reserved_and_duplicate_names() {
    let dir = SkillsDirectory::default();
    let help = sample_skill("help", "Reserved.", "nope");
    assert!(dir.replace(vec![help]).is_err());

    let dup_a = sample_skill("dup", "One.", "one");
    let dup_b = sample_skill("dup", "Two.", "two");
    assert!(dir.replace(vec![dup_a, dup_b]).is_err());
}

#[test]
fn collect_mounted_skills_respects_visibility_precedence_dotfiles_and_symlinks() {
    let workspace = tempfile::tempdir().unwrap();
    let project_skill = workspace.path().join("skills/shared");
    fs::create_dir_all(project_skill.join("references")).unwrap();
    fs::create_dir_all(project_skill.join(".git")).unwrap();
    fs::write(
        project_skill.join("SKILL.md"),
        "---\nname: shared\ndescription: Project version.\n---\nProject body.\n",
    )
    .unwrap();
    fs::write(project_skill.join("references/doc.md"), "Doc.\n").unwrap();
    fs::write(project_skill.join(".DS_Store"), "junk").unwrap();
    fs::write(project_skill.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();

    let extra_skill = workspace.path().join("skills/other");
    fs::create_dir_all(&extra_skill).unwrap();
    fs::write(
        extra_skill.join("SKILL.md"),
        "---\nname: other\ndescription: Other skill.\n---\nOther body.\n",
    )
    .unwrap();

    // Agent-private root shadows the project skill of the same name.
    let private_root = workspace.path().join("agents/coder/skills");
    let private_shared = private_root.join("shared");
    fs::create_dir_all(private_shared.join("bin")).unwrap();
    fs::write(
        private_shared.join("SKILL.md"),
        "---\nname: shared\ndescription: Private override.\n---\nPrivate body.\n",
    )
    .unwrap();
    let helper = private_shared.join("bin/run");
    fs::write(&helper, "#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();

    // Reserved skill name "help" produces a diagnostic and is never mounted.
    let help_skill = workspace.path().join("skills/help");
    fs::create_dir_all(&help_skill).unwrap();
    fs::write(
        help_skill.join("SKILL.md"),
        "---\nname: help\ndescription: Collides.\n---\nBody.\n",
    )
    .unwrap();
    let catalog = discover_skills(workspace.path());
    assert!(
        catalog.diagnostics.iter().any(|d| d.contains("reserved")),
        "{:?}",
        catalog.diagnostics
    );
    assert!(!catalog.skills.iter().any(|s| s.name == "help"));

    // Declared agent selecting `skills: []` sees only its private skill.
    let private_only = parse_agent(
        "coder",
        b"---\nname: Coder\ndescription: Codes.\nskills: []\n---\nCode.\n",
    )
    .unwrap();
    let mounted = collect_mounted_skills(&private_only, workspace.path(), &[private_root]).unwrap();
    assert_eq!(mounted.len(), 1);
    assert_eq!(mounted[0].name, "shared");
    assert_eq!(mounted[0].description, "Private override.");
    assert!(matches!(
        mounted[0].root.dirs["bin"].files["run"],
        SkillFile::Executable(_)
    ));

    // Declared agent selecting `skills: [shared]` gets project skill without dotfiles.
    let selected = parse_agent(
        "reader",
        b"---\nname: Reader\ndescription: Reads.\nskills: [shared]\n---\nRead.\n",
    )
    .unwrap();
    let mounted = collect_mounted_skills(&selected, workspace.path(), &[]).unwrap();
    let by_name: BTreeMap<_, _> = mounted.into_iter().map(|s| (s.name.clone(), s)).collect();
    assert_eq!(by_name.len(), 1);
    let shared = &by_name["shared"];
    assert!(!shared.root.files.contains_key(".DS_Store"));
    assert!(!shared.root.dirs.contains_key(".git"));
    assert!(shared.root.dirs["references"].files.contains_key("doc.md"));

    // Symlinks: internal regular-file symlinks are allowed, while escaping,
    // broken, and directory symlinks are skipped without failing the turn.
    let outside = workspace.path().join("secret.txt");
    fs::write(&outside, "secret").unwrap();
    symlink(&outside, project_skill.join("leak.txt")).unwrap();
    symlink(
        project_skill.join("references/doc.md"),
        project_skill.join("doc-alias.md"),
    )
    .unwrap();
    symlink(
        project_skill.join("references"),
        project_skill.join("refs-loop"),
    )
    .unwrap();
    symlink(
        project_skill.join("does-not-exist"),
        project_skill.join("dangling.md"),
    )
    .unwrap();

    let mounted = collect_mounted_skills(&selected, workspace.path(), &[]).unwrap();
    let shared = &mounted[0];
    assert!(!shared.root.files.contains_key("leak.txt"));
    assert!(!shared.root.files.contains_key("dangling.md"));
    assert!(!shared.root.dirs.contains_key("refs-loop"));
    assert!(!shared.root.files.contains_key("refs-loop"));
    assert!(matches!(
        &shared.root.files["doc-alias.md"],
        SkillFile::Regular(bytes) if bytes.as_ref() == b"Doc.\n"
    ));
}
