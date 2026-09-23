//! Checks that identifiers, workspace paths, actor views and timeouts are
//! validated before anything touches the filesystem or a shell.

use super::*;
use crate::protocol::{
    tests::support::{TestDirectory, create_actor_view, create_skill_index, create_workspace},
    wire::{DEFAULT_TIMEOUT_MS, MAX_TIMEOUT_MS},
};
use std::{fs, os::unix::fs::symlink};

#[test]
fn identifiers_and_workspaces_reject_ambiguous_paths() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    let alpha = create_workspace(root, "alpha");
    symlink(&alpha, root.join("alias")).unwrap();

    assert!(SessionId::parse("agent-a").is_ok());
    assert!(SessionId::parse("").is_err());
    assert!(SessionId::parse("../agent").is_err());
    assert!(WorkspaceName::parse("alpha").is_ok());
    assert!(WorkspaceName::parse("..").is_err());
    for invalid in [
        "/alpha",
        "alpha/../beta",
        "alpha//beta",
        "./alpha",
        "alpha/",
        "a\0b",
    ] {
        assert!(WorkspaceName::parse(invalid).is_err(), "{invalid:?}");
    }
    fs::create_dir_all(root.join("nested/My project")).unwrap();
    assert!(select_workspace(root, &WorkspaceName::parse("nested/My project").unwrap()).is_ok());
    let outside = TestDirectory::create();
    symlink(outside.root.as_path(), root.join("escape")).unwrap();
    fs::create_dir(outside.root.as_path().join("child")).unwrap();
    assert!(select_workspace(root, &WorkspaceName::parse("escape/child").unwrap()).is_err());
    assert!(select_workspace(root, &WorkspaceName::parse("alpha").unwrap()).is_ok());
    assert!(select_workspace(root, &WorkspaceName::parse("alias").unwrap()).is_err());
}

#[test]
fn actors_require_complete_direct_child_views() {
    let directory = TestDirectory::create();
    let TestDirectory { root } = &directory;
    let actors = root.join("actors");
    fs::create_dir(&actors).unwrap();
    let actor = create_actor_view(&actors, "p-42");
    create_skill_index(&actor);

    assert!(ActorId::parse("p-42").is_ok());
    assert!(ActorId::parse("").is_err());
    assert!(ActorId::parse("../p-42").is_err());
    assert_eq!(
        select_actor(&actors, &ActorId::parse("p-42").unwrap()).unwrap(),
        actor
    );

    let incomplete = actors.join("incomplete");
    fs::create_dir(&incomplete).unwrap();
    fs::write(incomplete.join("self"), b"incomplete\n").unwrap();
    assert!(select_actor(&actors, &ActorId::parse("incomplete").unwrap()).is_err());

    fs::write(actors.join("regular"), b"not a directory").unwrap();
    assert!(select_actor(&actors, &ActorId::parse("regular").unwrap()).is_err());

    let linked_file = actors.join("linked-file");
    fs::create_dir(&linked_file).unwrap();
    symlink(actor.join("help"), linked_file.join("help")).unwrap();
    fs::write(linked_file.join("self"), b"linked-file\n").unwrap();
    create_skill_index(&linked_file);
    assert!(select_actor(&actors, &ActorId::parse("linked-file").unwrap()).is_err());

    create_actor_view(&actors, "missing-skills");
    assert!(select_actor(&actors, &ActorId::parse("missing-skills").unwrap()).is_err());

    let regular_skills = create_actor_view(&actors, "regular-skills");
    fs::write(regular_skills.join("skills"), b"not a directory").unwrap();
    assert!(select_actor(&actors, &ActorId::parse("regular-skills").unwrap()).is_err());

    let linked_skills = create_actor_view(&actors, "linked-skills");
    symlink(actor.join("skills"), linked_skills.join("skills")).unwrap();
    assert!(select_actor(&actors, &ActorId::parse("linked-skills").unwrap()).is_err());

    let missing_skill_help = create_actor_view(&actors, "missing-skill-help");
    fs::create_dir(missing_skill_help.join("skills")).unwrap();
    assert!(select_actor(&actors, &ActorId::parse("missing-skill-help").unwrap()).is_err());

    let directory_skill_help = create_actor_view(&actors, "directory-skill-help");
    fs::create_dir(directory_skill_help.join("skills")).unwrap();
    fs::create_dir(directory_skill_help.join("skills/help")).unwrap();
    assert!(select_actor(&actors, &ActorId::parse("directory-skill-help").unwrap()).is_err());

    let linked_skill_help = create_actor_view(&actors, "linked-skill-help");
    fs::create_dir(linked_skill_help.join("skills")).unwrap();
    symlink(
        actor.join("skills/help"),
        linked_skill_help.join("skills/help"),
    )
    .unwrap();
    assert!(select_actor(&actors, &ActorId::parse("linked-skill-help").unwrap()).is_err());

    symlink(&actor, actors.join("alias")).unwrap();
    assert!(select_actor(&actors, &ActorId::parse("alias").unwrap()).is_err());
    assert!(select_actor(&actors, &ActorId::parse("missing").unwrap()).is_err());
}

#[test]
fn request_timeout_applies_defaults_and_bounds() {
    assert_eq!(
        request_timeout(None).unwrap(),
        Duration::from_millis(DEFAULT_TIMEOUT_MS)
    );
    assert_eq!(
        request_timeout(Some(MAX_TIMEOUT_MS)).unwrap(),
        Duration::from_millis(MAX_TIMEOUT_MS)
    );
    assert_eq!(
        request_timeout(Some(0)).unwrap_err(),
        "timeout_ms must be greater than zero"
    );
    assert_eq!(
        request_timeout(Some(MAX_TIMEOUT_MS + 1)).unwrap_err(),
        format!("timeout_ms cannot exceed {MAX_TIMEOUT_MS}")
    );
}
