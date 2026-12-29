use std::time::Instant;

use super::*;

fn set(kind: Kind, tool: &str, key: &str, paths: &str) -> UniqueKeySet {
    UniqueKeySet {
        name: "migrations".into(),
        paths: vec![paths.into()],
        key: key.into(),
        compare: Compare::Numeric,
        kind,
        tool: tool.into(),
        environments: Vec::new(),
    }
}

fn sequential() -> UniqueKeySet {
    set(
        Kind::Sequential,
        "sqlx",
        r"^(\d+)_",
        "core/migrations/*.sql",
    )
}

fn files(names: &[&str]) -> Vec<FileEntry> {
    names.iter().map(|n| FileEntry::new(*n)).collect()
}

#[test]
fn sequential_repeated_key_names_set_key_and_files_fast() {
    let base = files(&[
        "core/migrations/0426_a.sql",
        "core/migrations/0427_base.sql",
    ]);
    let branch = files(&[
        "core/migrations/0426_a.sql",
        "core/migrations/0427_branch.sql",
    ]);
    let start = Instant::now();
    let found = detect(&sequential(), &base, &branch);
    assert!(start.elapsed().as_secs_f64() < 2.0);
    assert_eq!(found.len(), 1);
    let c = &found[0];
    assert_eq!((c.set.as_str(), c.key.as_str()), ("migrations", "427"));
    assert_eq!(c.kind, CollisionKind::DuplicateKey);
    assert_eq!(
        c.files,
        [
            "core/migrations/0427_base.sql",
            "core/migrations/0427_branch.sql"
        ]
    );
    let msg = c.message();
    assert!(
        msg.contains("migrations") && msg.contains("0427_branch.sql"),
        "{msg}"
    );
    assert!(c.recipe.contains("renumber"));
}

#[test]
fn sequential_reports_gaps_and_ignores_other_paths() {
    let branch = files(&[
        "core/migrations/0001_a.sql",
        "core/migrations/0004_b.sql",
        "docs/0001_x.sql",
    ]);
    let found = detect(&sequential(), &[], &branch);
    let keys: Vec<_> = found.iter().map(|c| (c.key.as_str(), c.kind)).collect();
    assert_eq!(keys, [("2", CollisionKind::Gap), ("3", CollisionKind::Gap)]);
}

#[test]
fn sequential_clean_is_empty_and_same_file_is_not_a_collision() {
    let both = files(&["core/migrations/0001_a.sql", "core/migrations/0002_b.sql"]);
    assert!(detect(&sequential(), &both, &both).is_empty());
}

#[test]
fn timestamp_without_repeats_is_empty_and_repeats_collide() {
    let ts = set(Kind::Timestamp, "rails", r"^(\d{14})_", "db/migrate/*.rb");
    let ok = files(&[
        "db/migrate/20261201000000_a.rb",
        "db/migrate/20261205000000_b.rb",
    ]);
    assert!(detect(&ts, &ok, &ok).is_empty());
    let dup = files(&[
        "db/migrate/20261201000000_a.rb",
        "db/migrate/20261201000000_b.rb",
    ]);
    let found = detect(&ts, &[], &dup);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].key, "20261201000000");
}

fn rev(id: &str, down: &str) -> String {
    format!("revision = '{id}'\ndown_revision = {down}\n")
}

fn alembic_set() -> UniqueKeySet {
    set(Kind::Graph, "alembic", r"^(\w+)_", "alembic/versions/*.py")
}

#[test]
fn alembic_two_heads_then_merge_revision_is_empty() {
    let a = FileEntry::with_content("alembic/versions/a_init.py", rev("a", "None"));
    let b = FileEntry::with_content("alembic/versions/b_base.py", rev("b", "'a'"));
    let c = FileEntry::with_content("alembic/versions/c_branch.py", rev("c", "\"a\""));
    let found = detect(
        &alembic_set(),
        &[a.clone(), b.clone()],
        &[a.clone(), c.clone()],
    );
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].kind, CollisionKind::MultipleHeads);
    assert_eq!(found[0].key, "b, c");
    assert!(found[0].recipe.contains("alembic merge heads"));

    let merge = FileEntry::with_content("alembic/versions/d_merge.py", rev("d", "('b', 'c')"));
    let after = [a, b, c, merge];
    assert!(detect(&alembic_set(), &[], &after).is_empty());
}

#[test]
fn prisma_keys_come_from_the_migration_directory() {
    let prisma = set(
        Kind::Timestamp,
        "prisma",
        r"^(\d+)_",
        "prisma/migrations/*/migration.sql",
    );
    let base = files(&[
        "prisma/migrations/20261201000000_init/migration.sql",
        "prisma/migrations/20261205000000_base/migration.sql",
    ]);
    assert!(detect(&prisma, &base, &base).is_empty());
    let branch = files(&["prisma/migrations/20261205000000_branch/migration.sql"]);
    let found = detect(&prisma, &base, &branch);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].key, "20261205000000");
    assert_eq!(found[0].kind, CollisionKind::DuplicateKey);
    assert_eq!(
        found[0].files,
        [
            "prisma/migrations/20261205000000_base/migration.sql",
            "prisma/migrations/20261205000000_branch/migration.sql"
        ]
    );
}

fn django_set() -> UniqueKeySet {
    set(Kind::Graph, "django", r"^(\d+)_", "*/migrations/*.py")
}

fn django_file(path: &str, dependencies: &str) -> FileEntry {
    FileEntry::with_content(
        path,
        format!(
            "class Migration(migrations.Migration):\n    dependencies = [{dependencies}]\n    \
             operations = []\n"
        ),
    )
}

#[test]
fn django_heads_are_computed_per_app_and_a_merge_clears_them() {
    let base = [
        django_file("blog/migrations/0001_initial.py", ""),
        django_file("blog/migrations/0002_base.py", "('blog', '0001_initial')"),
        django_file(
            "shop/migrations/0001_initial.py",
            "\n        # (\"blog\", \"0002_base\") is not read\n        \
             migrations.swappable_dependency(settings.AUTH_USER_MODEL),\n        \
             (\"blog\", \"0001_initial\"),\n    ",
        ),
        FileEntry::with_content("blog/migrations/__init__.py", ""),
    ];
    assert!(detect(&django_set(), &base, &base).is_empty());

    let branch = django_file(
        "blog/migrations/0002_branch.py",
        "\n        (\"blog\", \"0001_initial\"),\n    ",
    );
    let found = detect(&django_set(), &base, std::slice::from_ref(&branch));
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, CollisionKind::MultipleHeads);
    assert_eq!(found[0].key, "blog.0002_base, blog.0002_branch");
    assert_eq!(
        found[0].files,
        [
            "blog/migrations/0002_base.py",
            "blog/migrations/0002_branch.py"
        ]
    );
    assert!(found[0].recipe.contains("makemigrations --merge"));

    let merge = django_file(
        "blog/migrations/0003_merge.py",
        "('blog', '0002_base'), ('blog', '0002_branch')",
    );
    assert!(detect(&django_set(), &base, &[branch, merge]).is_empty());
}

#[test]
fn django_squashes_and_custom_labels_are_one_head() {
    let squashed = [
        django_file("blog/migrations/0001_initial.py", ""),
        django_file("blog/migrations/0002_a.py", "('blog', '0001_initial')"),
        FileEntry::with_content(
            "blog/migrations/0001_squashed.py",
            "class Migration(migrations.Migration):\n    replaces = [('blog', '0001_initial'), \
             ('blog', '0002_a')]\n    dependencies = []\n",
        ),
        django_file("blog/migrations/0003_b.py", "('blog', '0002_a')"),
    ];
    assert!(detect(&django_set(), &[], &squashed).is_empty());

    let relabelled = [
        django_file("blog/migrations/0001_initial.py", ""),
        django_file("blog/migrations/0002_a.py", "('weblog', '0001_initial')"),
    ];
    assert!(detect(&django_set(), &[], &relabelled).is_empty());
}

#[test]
fn alembic_reader_handles_annotations_and_comments() {
    let text = "revision: str = \"x1\"\ndown_revision: Union[str, None] = 'x0'  # parent\n";
    let r = alembic::parse(text).unwrap();
    assert_eq!(
        (r.id.as_str(), r.down.as_slice()),
        ("x1", ["x0".to_owned()].as_slice())
    );
    assert!(alembic::parse("print('hi')").is_none());
}

#[test]
fn config_reads_project_json_and_rejects_bad_regex() {
    let body = r#"{"id":"p","unique_keys":[{"name":"m","paths":["a/*.sql"],"key":"^(\\d+)_",
        "compare":"numeric","kind":"sequential","environments":[{"name":"prod","ref":"origin/prod"}]}]}"#;
    let sets = parse_project_json(body).unwrap();
    assert_eq!(sets[0].tool, "unknown");
    assert_eq!(
        sets[0].environments[0].git_ref.as_deref(),
        Some("origin/prod")
    );
    assert!(parse_project_json(r#"{"id":"p"}"#).unwrap().is_empty());
    let two = body.replace(r"^(\\d+)_", r"^(\\d+)(_)");
    assert!(
        parse_project_json(&two)
            .unwrap_err()
            .contains("one capture group")
    );
}

#[test]
fn applied_counts_base_tags_and_declared_environments_only() {
    let mut s = sequential();
    s.environments.push(Environment {
        name: "prod".into(),
        git_ref: None,
    });
    let env = |name: &str, f: &str| EnvironmentFiles {
        name: name.into(),
        files: vec![f.into()],
    };
    let got = applied(
        &s,
        &["core/migrations/0001_a.sql".into()],
        &[vec!["core/migrations/0002_b.sql".into()]],
        &[
            env("prod", "core/migrations/0003_c.sql"),
            env("alice", "core/migrations/0004_d.sql"),
        ],
    );
    assert!(got.is_applied("core/migrations/0001_a.sql"));
    assert!(got.is_applied("core\\migrations\\0002_b.sql"));
    assert!(got.is_applied("core/migrations/0003_c.sql"));
    assert!(!got.is_applied("core/migrations/0004_d.sql"));
    assert!(got.is_key_applied("3") && !got.is_key_applied("4"));
}

#[test]
fn detector_is_fast_on_a_large_repository() {
    let names: Vec<String> = (1..=20_000)
        .map(|n| format!("core/migrations/{n:05}_m.sql"))
        .collect();
    let mut branch: Vec<FileEntry> = names.iter().map(|n| FileEntry::new(n.as_str())).collect();
    branch.push(FileEntry::new("core/migrations/10000_other.sql"));
    let start = Instant::now();
    let found = detect(&sequential(), &[], &branch);
    assert!(start.elapsed().as_secs_f64() < 2.0);
    assert_eq!(found.len(), 1);
}
