
/// A live backup of the upgraded v3 scope project, restored to a fresh path
/// and reopened, keeps every rule ID, kind, pattern and creation time, the
/// scope labels of filtered history, notes and colors, saved filters and the
/// captured binary bodies exactly as they were at the snapshot boundary. The
/// highest rule ID ever issued travels with the snapshot, so the restored
/// copy never reissues an ID removed before the backup. Changes after the
/// backup stay on the original, and a restore never replaces an existing
/// file.
#[test]
fn v3_scope_rules_survive_live_backup_restore_and_reopen_with_notes_and_saved_filters() {
    let dir = TempDir::new("snapshot");
    let original = dir.join("original.wbproj");
    fs::write(&original, SCOPE_RULES_V3).unwrap();
    let baseline_copy = dir.join("baseline.wbproj");
    fs::write(&baseline_copy, SCOPE_RULES_V3).unwrap();
    let baseline = evidence(&baseline_copy);
    let binary = (vec![0, 255, 65, 128, 0, 90], vec![1, 0, 254]);

    // Upgrade, then write a note, a color and a saved filter with the v4 core.
    let mut project = Project::open(&original).unwrap();
    assert_eq!(project.info().format_version, PROJECT_FORMAT_VERSION);
    let first = project
        .list_exchanges(ListOrder::Ascending, Some(1), None)
        .unwrap()
        .remove(0)
        .id;
    let note = Annotation {
        color: Some(AnnotationColor::Purple),
        note: "binary login probe".into(),
    };
    project.write_annotation(first, &note).unwrap();
    let filter = project
        .save_history_filter("Example hosts", " host = app.example.test ")
        .unwrap();
    project.close().unwrap();

    // A rule removed before the backup sets the high-water mark the snapshot
    // must carry.
    let mut core = WorkbenchCore::new();
    let info = core.open_project(&original).unwrap();
    let removed_before = core
        .add_scope_rule(&info.id, ScopeKind::In, "removed-before-backup.test")
        .unwrap();
    assert!(removed_before.id.as_i64() > 4);
    core.remove_scope_rule(&info.id, removed_before.id).unwrap();
    assert_eq!(rules(&core), fixture_rules());
    let app_only = "host = app.example.test";
    let filtered = vec![
        (
            "app.example.test:8080/logout?next=/".to_string(),
            ScopeLabel::Out,
        ),
        ("app.example.test/home".to_string(), ScopeLabel::In),
    ];
    assert_eq!(labels(&core, ""), fixture_labels());
    assert_eq!(labels(&core, app_only), filtered);

    // Live backup while the workbench holds the project.
    let backup = dir.join("backup.wbproj");
    core.open_reader().unwrap().backup_to(&backup).unwrap();
    let backup_bytes = fs::read(&backup).unwrap();
    assert_eq!(header_u32(&backup, 60), PROJECT_FORMAT_VERSION);
    assert!(scope_ids_are_non_reusable(&backup));

    // Changes after the snapshot boundary stay on the original.
    let late = core
        .add_scope_rule(&info.id, ScopeKind::Out, "other.test")
        .unwrap();
    assert!(late.id > removed_before.id);
    core.save_annotation(&info.id, first, Annotation::default())
        .unwrap();
    core.remove_history_filter(&filter.name).unwrap();
    core.close_project().unwrap();

    // Restore to a fresh destination. Neither an existing destination nor
    // the original is ever replaced.
    let restored = dir.join("restored.wbproj");
    restore_backup(&backup, &restored).unwrap();
    let restored_bytes = fs::read(&restored).unwrap();
    let original_bytes = fs::read(&original).unwrap();
    assert!(restore_backup(&backup, &restored).is_err());
    assert!(restore_backup(&backup, &original).is_err());
    assert_eq!(fs::read(&restored).unwrap(), restored_bytes);
    assert_eq!(fs::read(&original).unwrap(), original_bytes);
    assert_eq!(fs::read(&backup).unwrap(), backup_bytes);

    // Reopened twice, the restored copy shows the snapshot exactly.
    for _ in 0..2 {
        let info = core.open_project(&restored).unwrap();
        assert_eq!(info.format_version, PROJECT_FORMAT_VERSION);
        assert_eq!(info.id.as_str(), SCOPE_PROJECT_ID);
        assert!(core.pre_upgrade_backup().is_none());
        assert_eq!(rules(&core), fixture_rules());
        assert_eq!(labels(&core, ""), fixture_labels());
        assert_eq!(labels(&core, app_only), filtered);
        assert_eq!(
            core.saved_history_filters().unwrap(),
            std::slice::from_ref(&filter)
        );
        core.close_project().unwrap();
        assert_eq!(evidence(&restored), baseline, "restore changed evidence");

        let project = Project::open(&restored).unwrap();
        assert_eq!(
            project.read_annotation(first).unwrap().unwrap().annotation,
            note
        );
        assert_eq!(first_bodies(&project), binary);
        project.close().unwrap();
    }

    // The restored copy never reissues the ID removed before the backup.
    let info = core.open_project(&restored).unwrap();
    let next = core
        .add_scope_rule(&info.id, ScopeKind::In, "restored.test")
        .unwrap();
    assert!(
        next.id > removed_before.id,
        "the restored copy reissued an ID removed before the backup"
    );
    core.remove_scope_rule(&info.id, next.id).unwrap();
    core.close_project().unwrap();
    core.open_project(&restored).unwrap();
    let again = core
        .add_scope_rule(&info.id, ScopeKind::In, "restored-again.test")
        .unwrap();
    assert!(again.id > next.id, "the restored copy reissued a removed ID");
    core.close_project().unwrap();

    // The original kept its own later changes and evidence.
    core.open_project(&original).unwrap();
    let original_rules = rules(&core);
    assert_eq!(original_rules[..4], fixture_rules()[..]);
    assert_eq!(
        original_rules.last().map(|r| (r.0, r.2.as_str())),
        Some((late.id.as_i64(), "other.test"))
    );
    assert!(core.saved_history_filters().unwrap().is_empty());
    assert_eq!(core.read_annotation(first).unwrap(), None);
    core.close_project().unwrap();
    assert_eq!(evidence(&original), baseline);
}

/// A v3 project from before scope rules gains the optional table through the
/// upgrade, and a rule added afterwards survives a live backup and restore
/// with its saved filter and evidence.
#[test]
fn v3_project_without_scope_table_carries_new_rules_through_snapshots() {
    let dir = TempDir::new("no-table-snapshot");
    let original = dir.join("original.wbproj");
    fs::write(&original, SAVED_FILTER_V3).unwrap();
    let baseline_copy = dir.join("baseline.wbproj");
    fs::write(&baseline_copy, SAVED_FILTER_V3).unwrap();
    let baseline = evidence(&baseline_copy);
    let expected_filter = SavedHistoryFilter {
        name: "IPv6 success".into(),
        query: "  HOST = [::1] And status = 200  ".into(),
        grammar_version: 1,
    };

    let mut core = WorkbenchCore::new();
    let info = core.open_project(&original).unwrap();
    assert!(core.scope_rules().unwrap().is_empty());
    let rule = core
        .add_scope_rule(&info.id, ScopeKind::In, "[::1]")
        .unwrap();
    let labelled: Vec<_> = labels(&core, "").into_iter().map(|(_, l)| l).collect();
    assert_eq!(labelled, [ScopeLabel::In]);
    let backup = dir.join("backup.wbproj");
    core.open_reader().unwrap().backup_to(&backup).unwrap();
    core.close_project().unwrap();
    assert!(scope_ids_are_non_reusable(&backup));

    let restored = dir.join("restored.wbproj");
    restore_backup(&backup, &restored).unwrap();
    core.open_project(&restored).unwrap();
    let stored = core.scope_rules().unwrap();
    assert_eq!(stored.rules().len(), 1);
    assert_eq!(
        (stored.rules()[0].id, stored.rules()[0].kind),
        (rule.id, ScopeKind::In)
    );
    assert_eq!(
        core.saved_history_filters().unwrap(),
        std::slice::from_ref(&expected_filter)
    );
    core.close_project().unwrap();
    assert_eq!(evidence(&restored), baseline);
    assert_eq!(evidence(&original), baseline);
}
