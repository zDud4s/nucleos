//! One sample project per tool (criterion 8), plus the read-only and false-positive guarantees.

use std::path::Path;

use super::*;
use crate::unique_keys::{Compare, FileEntry, detect, parse_project_json};

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (path, content) in files {
        let file = dir.path().join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, content).unwrap();
    }
    dir
}

fn only(dir: &Path) -> ProposedSet {
    let mut proposal = propose(dir).unwrap();
    assert_eq!(proposal.sets.len(), 1, "{proposal:?}");
    proposal.sets.remove(0)
}

fn assert_set(p: &ProposedSet, tool: &str, kind: Kind, paths: &[&str], matched: &[&str]) {
    assert_eq!(p.set.tool, tool);
    assert_eq!(p.set.kind, kind);
    assert_eq!(p.set.paths, paths);
    assert_eq!(p.matched, matched);
}

fn assert_suggests(p: &ProposedSet) {
    let r = p.recommendation.as_ref().expect("a recommendation");
    assert!(r.suggestion.contains("timestamp"), "{r:?}");
    assert_eq!(
        r.cost_of_staying_sequential.is_some(),
        p.set.kind == Kind::Sequential
    );
}

#[test]
fn rails_is_timestamp() {
    let dir = project(&[("db/migrate/20240101120000_create_users.rb", "")]);
    let p = only(dir.path());
    assert_set(
        &p,
        "rails",
        Kind::Timestamp,
        &["db/migrate/*.rb"],
        &["db/migrate/20240101120000_create_users.rb"],
    );
    assert_eq!(p.set.name, "migrations");
    assert_suggests(&p);
}

#[test]
fn prisma_is_timestamp_and_checked_by_directory_name() {
    let dir = project(&[
        ("prisma/schema.prisma", ""),
        ("prisma/migrations/migration_lock.toml", ""),
        ("prisma/migrations/20240101120000_init/migration.sql", ""),
    ]);
    let p = only(dir.path());
    assert_set(
        &p,
        "prisma",
        Kind::Timestamp,
        &["prisma/migrations/*/migration.sql"],
        &["prisma/migrations/20240101120000_init/migration.sql"],
    );
    assert!(p.warnings.is_empty(), "{p:?}");
    assert_suggests(&p);
    let files = [
        FileEntry::new("prisma/migrations/20240101120000_init/migration.sql"),
        FileEntry::new("prisma/migrations/20240101120000_other/migration.sql"),
    ];
    assert_eq!(detect(&p.set, &files, &[]).len(), 1);
}

#[test]
fn golang_migrate_follows_the_file_names_and_leaves_down_files_out() {
    for (id, kind) in [
        ("1700000000", Kind::Timestamp),
        ("000001", Kind::Sequential),
    ] {
        let up = format!("db/migrations/{id}_init.up.sql");
        let down = format!("db/migrations/{id}_init.down.sql");
        let dir = project(&[("go.mod", "module x\n"), (&up, ""), (&down, "")]);
        let p = only(dir.path());
        assert_set(
            &p,
            "golang-migrate",
            kind,
            &["db/migrations/*.up.sql"],
            &[&up],
        );
        assert_suggests(&p);
        let files = [FileEntry::new(up.clone()), FileEntry::new(down)];
        assert!(detect(&p.set, &files, &[]).is_empty());
    }
}

#[test]
fn sqlx_follows_the_file_names() {
    for (id, kind) in [
        ("20240101120000", Kind::Timestamp),
        ("0001", Kind::Sequential),
    ] {
        let file = format!("core/migrations/{id}_init.sql");
        let dir = project(&[
            ("core/Cargo.toml", "[dependencies]\nsqlx = \"0.8\"\n"),
            (&file, ""),
        ]);
        let p = only(dir.path());
        assert_set(&p, "sqlx", kind, &["core/migrations/*.sql"], &[&file]);
        assert_suggests(&p);
    }
}

#[test]
fn mixed_sqlx_naming_is_timestamp_so_the_jump_is_not_a_gap() {
    let dir = project(&[
        ("Cargo.toml", "sqlx = \"0.8\""),
        ("migrations/0001_a.sql", ""),
        ("migrations/20260101000000_b.sql", ""),
    ]);
    let p = only(dir.path());
    assert_eq!(p.set.kind, Kind::Timestamp);
    assert_eq!(p.warnings.len(), 1);
    let files: Vec<FileEntry> = p.matched.iter().map(|f| f.as_str().into()).collect();
    assert!(detect(&p.set, &files, &[]).is_empty());
}

#[test]
fn alembic_is_a_graph() {
    let dir = project(&[(
        "alembic/versions/ab12_init.py",
        "revision = 'ab12'\ndown_revision = None\n",
    )]);
    let p = only(dir.path());
    assert_set(
        &p,
        "alembic",
        Kind::Graph,
        &["alembic/versions/*.py"],
        &["alembic/versions/ab12_init.py"],
    );
    assert!(p.recommendation.is_none());
}

#[test]
fn django_is_one_graph_per_app() {
    let body = "class Migration(migrations.Migration):\n    pass\n";
    let dir = project(&[
        ("blog/migrations/__init__.py", ""),
        ("blog/migrations/0001_initial.py", body),
        ("shop/migrations/0001_initial.py", body),
    ]);
    let sets = propose(dir.path()).unwrap().sets;
    assert_eq!(sets.len(), 2);
    assert_set(
        &sets[0],
        "django",
        Kind::Graph,
        &["blog/migrations/*.py"],
        &["blog/migrations/0001_initial.py"],
    );
    assert_ne!(sets[0].set.name, sets[1].set.name);
    assert!(sets.iter().all(|s| s.warnings.is_empty()), "{sets:?}");
}

#[test]
fn flyway_is_sequential() {
    let dir = project(&[
        ("src/main/resources/db/migration/V1__init.sql", ""),
        ("src/main/resources/db/migration/R__view.sql", ""),
    ]);
    let p = only(dir.path());
    assert_set(
        &p,
        "flyway",
        Kind::Sequential,
        &["src/main/resources/db/migration/V*.sql"],
        &["src/main/resources/db/migration/V1__init.sql"],
    );
    assert_eq!(p.set.compare, Compare::Numeric);
    assert_suggests(&p);
}

#[test]
fn goose_is_sequential_or_timestamp_by_name() {
    for (id, kind) in [
        ("00001", Kind::Sequential),
        ("20240101120000", Kind::Timestamp),
    ] {
        let file = format!("migrations/{id}_init.sql");
        let dir = project(&[("go.mod", "module x\n"), (&file, "-- +goose Up\n")]);
        let p = only(dir.path());
        assert_set(&p, "goose", kind, &["migrations/*.sql"], &[&file]);
        assert_suggests(&p);
    }
}

#[test]
fn unrecognised_sql_and_dependency_folders_propose_nothing() {
    let dir = project(&[
        ("sql/0001_seed.sql", ""),
        ("node_modules/x/db/migrate/20240101120000_a.rb", ""),
    ]);
    let proposal = propose(dir.path()).unwrap();
    assert!(proposal.sets.is_empty(), "{proposal:?}");
    assert_eq!(proposal.notes.len(), 1);
}

#[test]
fn proposing_and_rendering_writes_nothing_and_the_fragment_loads() {
    let declared = r#"{"state_dir":"x"}"#;
    let dir = project(&[
        (".nucleos/workflow/project.json", declared),
        ("db/migrate/20240101120000_a.rb", ""),
    ]);
    let before = scan::Repo::read(dir.path()).unwrap().dirs;
    let proposal = propose(dir.path()).unwrap();
    let text = proposal.render();
    assert!(text.contains("owner approval"));
    assert!(text.contains("db/migrate/20240101120000_a.rb"));
    assert_eq!(scan::Repo::read(dir.path()).unwrap().dirs, before);
    let file = dir.path().join(".nucleos/workflow/project.json");
    assert_eq!(std::fs::read_to_string(file).unwrap(), declared);
    let sets = parse_project_json(&proposal.project_json_fragment()).unwrap();
    assert_eq!(sets, [proposal.sets[0].set.clone()]);
}

#[test]
fn an_already_declared_set_is_not_proposed_again() {
    let declared = r#"{"unique_keys":[{"name":"m","paths":["db/migrate/*.rb"],
        "key":"^(\\d+)_","compare":"numeric","kind":"timestamp","tool":"rails"}]}"#;
    let dir = project(&[
        (".nucleos/workflow/project.json", declared),
        ("db/migrate/20240101120000_a.rb", ""),
    ]);
    let proposal = propose(dir.path()).unwrap();
    assert!(proposal.sets.is_empty());
    assert!(proposal.notes[0].contains("already declared"));
}
