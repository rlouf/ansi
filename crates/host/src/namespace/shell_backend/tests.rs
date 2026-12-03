use super::*;
use std::os::unix::fs::PermissionsExt;

fn write_mock_controller(path: &Path) {
    std::fs::write(
        path,
        r#"#!/usr/bin/env python3
import json, os, sys
for line in sys.stdin:
    frame = json.loads(line)
    kind = frame["type"]
    if kind == "hello":
        out = {"type": "ready", "version": 1}
    elif kind == "open":
        out = {"type": "opened", "id": frame["id"], "session": frame["session"]}
    elif kind == "exec":
        out = {
            "type": "result",
            "id": frame["id"],
            "session": frame["session"],
            "exit_code": 0,
            "output": os.getcwd(),
        }
    elif kind == "shutdown":
        print(json.dumps({"type": "shutdown_complete"}), flush=True)
        break
    else:
        raise RuntimeError(f"unexpected frame: {frame}")
    print(json.dumps(out), flush=True)
"#,
    )
    .unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

struct Active;
impl AbortSignal for Active {
    fn reason(&self) -> Option<ansi_executor::AbortReason> {
        None
    }
}

#[test]
fn replacement_preserves_binding_but_retires_process_identity() {
    let mut session = Session::new("actor".into(), "workspace".into());
    session.opened = true;
    session.attached = true;
    let retired = session.incarnation.clone();
    session.lost();
    assert_ne!(session.incarnation, retired);
    assert_eq!(session.actor, "actor");
    assert_eq!(session.workspace, "workspace");
    assert!(!session.opened);
    assert!(!session.attached);
    assert!(session.reset);
}

#[test]
fn default_root_scopes_to_parent_shares_siblings_and_delegates() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let controller = root.join("controller");
    write_mock_controller(&controller);
    let projects = root.join("projects");
    let alpha = projects.join("alpha");
    let beta = projects.join("beta");
    let child = projects.join(".ansi-sessions/session-1");
    let other = root.join("other/gamma");
    for dir in [&alpha, &beta, &child, &other] {
        std::fs::create_dir_all(dir).unwrap();
    }

    let backend = ShellBackend::with_root(controller, root.join("unused.sock"), None, None);
    let out_alpha = backend
        .run(
            "s-alpha",
            &alpha,
            "pwd",
            Duration::from_secs(5),
            &Active,
            &mut || Ok(()),
        )
        .unwrap();
    assert_eq!(PathBuf::from(out_alpha.stdout), projects);
    assert!(backend.shares_controller(("s-alpha", &alpha), ("s-beta", &beta)));
    assert!(backend.shares_controller(("s-alpha", &alpha), ("s-child", &child)));
    assert!(!backend.shares_controller(("s-alpha", &alpha), ("s-other", &other)));

    let out_other = backend
        .run(
            "s-other",
            &other,
            "pwd",
            Duration::from_secs(5),
            &Active,
            &mut || Ok(()),
        )
        .unwrap();
    assert_eq!(PathBuf::from(out_other.stdout), root.join("other"));

    let (alpha_ctrl, _) = backend.attached_session("s-alpha").unwrap();
    let (other_ctrl, _) = backend.attached_session("s-other").unwrap();
    assert!(!Arc::ptr_eq(&alpha_ctrl, &other_ctrl));

    let (_, child_binding) = backend.session("s-child", &child).unwrap();
    assert_eq!(
        child_binding.process.lock().unwrap().workspace,
        ".ansi-sessions/session-1"
    );

    let switch_error = backend
        .run(
            "s-alpha",
            &other,
            "pwd",
            Duration::from_secs(5),
            &Active,
            &mut || Ok(()),
        )
        .err()
        .expect("switching workspace root must fail");
    assert_eq!(switch_error.kind(), io::ErrorKind::InvalidInput);
}

#[test]
fn explicit_workspace_root_shares_one_vm_and_rejects_outside_paths() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let controller = root.join("controller");
    write_mock_controller(&controller);
    let allowed = root.join("allowed");
    let nested = allowed.join("team/app");
    let sibling = allowed.join("tools");
    let outside = root.join("outside");
    for dir in [&nested, &sibling, &outside] {
        std::fs::create_dir_all(dir).unwrap();
    }

    let backend = ShellBackend::with_root(
        controller,
        root.join("unused.sock"),
        None,
        Some(allowed.clone()),
    );
    let output = backend
        .run(
            "s-nested",
            &nested,
            "pwd",
            Duration::from_secs(5),
            &Active,
            &mut || Ok(()),
        )
        .unwrap();
    assert_eq!(PathBuf::from(output.stdout), allowed);
    assert!(backend.shares_controller(("s-nested", &nested), ("s-sibling", &sibling)));

    let error = backend
        .run(
            "s-outside",
            &outside,
            "pwd",
            Duration::from_secs(5),
            &Active,
            &mut || Ok(()),
        )
        .err()
        .expect("workspace outside explicit root must fail");
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}
