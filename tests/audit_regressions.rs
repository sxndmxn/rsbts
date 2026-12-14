#![cfg(target_os = "linux")]

use lofty::{config::WriteOptions, ogg::VorbisComments, prelude::TagExt};
use rsbts::{
    catalog::EntityId,
    db::Library,
    import::{Action, ApprovalChoice, ImportExecutor, ImportOptions, ImportPlanner},
    provider::{
        EditionEvidence, MetadataProvider, ProviderEntityId, ProviderTrack, ReleaseCandidate,
        ReleaseQuery, SearchPage,
    },
    query::Query,
};
use rusqlite::Connection;
use std::path::Path;

type TestResult = Result<(), Box<dyn std::error::Error>>;
const RELEASE: &str = "550e8400-e29b-41d4-a716-446655440001";
const OTHER: &str = "550e8400-e29b-41d4-a716-446655440002";
const RECORDING: &str = "550e8400-e29b-41d4-a716-446655440003";

fn track(path: &Path, release: &str) -> TestResult {
    std::fs::copy("tests/fixtures/formats/flac.flac", path)?;
    let mut tags = VorbisComments::default();
    for (key, value) in [
        ("TITLE", "First"),
        ("ARTIST", "Björk"),
        ("ALBUM", "Test"),
        ("ALBUMARTIST", "Björk"),
        ("TRACKNUMBER", "1"),
        ("DISCNUMBER", "1"),
        ("MUSICBRAINZ_ALBUMID", release),
        ("MUSICBRAINZ_TRACKID", RECORDING),
        ("GENRE", "Rock"),
        ("LABEL", "Company"),
        ("DATE", "2020-02-01"),
    ] {
        tags.insert(key.into(), value.into());
    }
    tags.save_to_path(path, WriteOptions::new())?;
    Ok(())
}

struct Mock(&'static str);

#[async_trait::async_trait]
impl MetadataProvider for Mock {
    fn name(&self) -> &'static str {
        "musicbrainz"
    }
    async fn search_releases(&self, _: &ReleaseQuery, _: u32) -> rsbts::Result<SearchPage> {
        Ok(SearchPage::complete(vec![]))
    }
    async fn fetch_cover_art(&self, _: &str) -> rsbts::Result<Option<Vec<u8>>> {
        Ok(None)
    }
    async fn lookup_release(&self, id: &ProviderEntityId) -> rsbts::Result<ReleaseCandidate> {
        Ok(ReleaseCandidate {
            provider: self.name().into(),
            external_id: id.value().into(),
            title: "Test".into(),
            artist: "Björk".into(),
            year: Some(2020),
            provider_score: 1.0,
            edition: EditionEvidence {
                explicit_id: true,
                ..EditionEvidence::default()
            },
            tracks: vec![ProviderTrack {
                external_id: self.0.into(),
                release_track_external_id: None,
                title: "FIRST".into(),
                artist: "Björk".into(),
                number: Some(1),
                printed_position: Some("1".into()),
                disc: Some(1),
                length_ms: Some(1000),
                is_hidden: false,
                is_data_track: false,
                pregap_ms: None,
            }],
        })
    }
}
fn options(dir: &Path, threshold: f64) -> ImportOptions {
    ImportOptions {
        action: Action::InPlace,
        fetch_art: false,
        follow_symlinks: false,
        path_format: "$album/$title".into(),
        library_dir: dir.to_owned(),
        search_limit: 3,
        auto_accept_threshold: threshold,
        runner_up_margin: 0.05,
    }
}

#[tokio::test]
async fn direct_conflict_blocks_approval_and_provider_selection_keeps_evidence() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let db = root.join("library.db");
    let mut library = Library::open(&db)?;
    track(&root.join("song.flac"), RELEASE)?;
    for threshold in [0.85, 0.92] {
        let planner = ImportPlanner::new(&library, &Mock(OTHER), options(root, threshold));
        let plan = planner.plan(&[root.to_owned()]).await;
        let album = &plan.albums[0];
        assert!(!album.candidates[0].confidence.high_confidence);
        assert!(planner
            .approve(album, ApprovalChoice::Candidate(0))
            .await
            .is_err());
    }
    let planner = ImportPlanner::new(&library, &Mock(RECORDING), options(root, 0.92));
    let plan = planner.plan(&[root.to_owned()]).await;
    let approved = planner
        .approve(&plan.albums[0], ApprovalChoice::Candidate(0))
        .await?
        .ok_or("missing plan")?;
    ImportExecutor::new(&mut library).execute(approved)?;
    let conn = Connection::open(&db)?;
    assert_eq!(conn.query_row("SELECT count(*) FROM metadata_claims WHERE field='title' AND source_provider='musicbrainz' AND data_license='CC0-1.0' AND source_reference IS NOT NULL AND value_json='\"FIRST\"'",[],|r|r.get::<_,u32>(0))?,2);
    assert_eq!(
        conn.query_row("SELECT count(*) FROM provider_snapshots", [], |r| r
            .get::<_, u32>(0))?,
        1
    );
    Ok(())
}

#[tokio::test]
async fn editions_survive_replay_and_metadata_edits() -> TestResult {
    for ids in [[RELEASE, OTHER], [OTHER, RELEASE]] {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let db = root.join("library.db");
        let mut lib = Library::open(&db)?;
        for (index, id) in ids.into_iter().enumerate() {
            let dir = root.join(index.to_string());
            std::fs::create_dir(&dir)?;
            track(&dir.join("track.flac"), id)?;
            for pass in [1, 0] {
                let planner = ImportPlanner::new(&lib, &Mock(RECORDING), options(root, 0.92));
                let plan = planner.plan_existing_tags(std::slice::from_ref(&dir));
                let approved = planner
                    .approve(&plan.albums[0], ApprovalChoice::AsIs)
                    .await?
                    .ok_or("missing plan")?;
                assert_eq!(
                    ImportExecutor::new(&mut lib)
                        .execute(approved)?
                        .imported_tracks,
                    pass
                );
            }
        }
        let conn = Connection::open(&db)?;
        assert_eq!(
            conn.query_row(
                "SELECT count(DISTINCT album_id) FROM items WHERE track=1",
                [],
                |r| r.get::<_, u32>(0)
            )?,
            2
        );
        assert_eq!(
            lib.query_items(&Query::parse("artist:=~BJO\u{308}RK")?)?
                .len(),
            2
        );
        lib.modify_item(1, &["title=Changed".into(), "album=Moved".into()])?;
        assert_eq!(conn.query_row("SELECT r.title FROM items i JOIN recordings r ON i.recording_id=r.id WHERE i.id=1 AND i.release_track_id IS NULL",[],|r|r.get::<_,String>(0))?,"Changed");
        let report = Library::open_read_only(&db)?.audit()?;
        assert!(report.issues().is_empty(), "{report:?}");
    }
    Ok(())
}

#[test]
fn historical_standalone_and_multidisc_upgrade() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("catalog.db");
    let conn = Connection::open(&db)?;
    for migration in &rsbts::migrations::MIGRATIONS[..5] {
        conn.execute_batch(migration.sql)?;
    }
    conn.execute_batch("INSERT INTO albums(id,album,albumartist,added) VALUES (1,'Test','Artist','2025-01-01T00:00:00Z');")?;
    for (id, album, disc) in [(1, Some(1), 1), (2, Some(1), 2), (3, None, 1)] {
        conn.execute("INSERT INTO items (id,album_id,path,title,artist,album,disc,track,format,bitrate,length,added,mtime) VALUES (?1,?2,?3,'Song','Artist','Test',?4,5,'flac',1,1,'2025-01-01T00:00:00Z','2025-01-01T00:00:00Z')",rusqlite::params![id,album,tmp.path().join(id.to_string()).to_str(),disc])?;
    }
    drop(Library::open(&db)?);
    assert_eq!(
        conn.query_row("SELECT count(*) FROM media", [], |r| r.get::<_, u32>(0))?,
        2
    );
    assert_eq!(conn.query_row("SELECT count(*) FROM items WHERE recording_id IS NOT NULL AND release_track_id IS NULL",[],|r|r.get::<_,u32>(0))?,1);
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM release_tracks WHERE position=5",
            [],
            |r| r.get::<_, u32>(0)
        )?,
        2
    );
    conn.execute("DELETE FROM _migrations", [])?;
    drop(Library::open(&db)?);
    drop(Library::open_read_only(&db)?);
    Ok(())
}

#[test]
fn discogs_retry_is_atomic_and_idempotent() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let db = tmp.path().join("catalog.db");
    let library = Library::open(&db)?;
    let conn = Connection::open(&db)?;
    let row=br#"{"id":42,"formats":[],"labels":[],"identifiers":[],"credits":[],"genres":[],"styles":[]}"#;
    let entity = EntityId::new();
    let ingest = || library.ingest_discogs_cc0_jsonl(&row[..], |_| Ok(Some(entity.clone())));
    for n in 0..7 {
        conn.execute_batch(&format!("CREATE TRIGGER fail_claim BEFORE INSERT ON metadata_claims WHEN (SELECT count(*) FROM metadata_claims)={n} BEGIN SELECT RAISE(ABORT,'fault'); END;"))?;
        assert!(ingest().is_err());
        conn.execute_batch("DROP TRIGGER fail_claim;")?;
        assert_eq!(conn.query_row("SELECT (SELECT count(*) FROM metadata_claims)+(SELECT count(*) FROM provider_snapshots)",[],|r|r.get::<_,u32>(0))?,0);
    }
    ingest()?;
    ingest()?;
    assert_eq!(
        conn.query_row("SELECT count(*) FROM metadata_claims", [], |r| r
            .get::<_, u32>(0))?,
        7
    );
    Ok(())
}

#[tokio::test]
async fn approved_source_and_directory_must_survive_review() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let file = dir.join("track.flac");
    track(&file, RELEASE)?;
    let mut lib = Library::open(&dir.join("db"))?;
    let mut opts = options(&dir.join("music"), 0.92);
    opts.action = Action::Copy;
    let planner = ImportPlanner::new(&lib, &Mock(RECORDING), opts);
    let plan = planner.plan_existing_tags(std::slice::from_ref(&file));
    let old = file.metadata()?;
    let changed = dir.join("new");
    std::fs::copy(&file, &changed)?;
    std::fs::File::open(&changed)?.set_modified(old.modified()?)?;
    std::fs::rename(changed, &file)?;
    assert!(planner
        .approve(&plan.albums[0], ApprovalChoice::AsIs)
        .await
        .is_err());
    std::fs::create_dir_all(dir.join("music/Test"))?;
    let plan = planner.plan_existing_tags(&[file]);
    let approved = planner
        .approve(&plan.albums[0], ApprovalChoice::AsIs)
        .await?
        .ok_or("plan")?;
    std::fs::rename(dir.join("music/Test"), dir.join("old"))?;
    std::fs::create_dir(dir.join("music/Test"))?;
    assert!(ImportExecutor::new(&mut lib).execute(approved).is_err());
    assert_eq!(std::fs::read_dir(dir.join("music/Test"))?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn link_rollback_after_catalog_failure_is_repeatable() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    let file = dir.join("track.flac");
    track(&file, RELEASE)?;
    let db = dir.join("db");
    let mut lib = Library::open(&db)?;
    let mut opts = options(&dir.join("music"), 0.92);
    opts.action = Action::Link;
    let planner = ImportPlanner::new(&lib, &Mock(RECORDING), opts);
    let plan = planner.plan_existing_tags(std::slice::from_ref(&file));
    let approved = planner
        .approve(&plan.albums[0], ApprovalChoice::AsIs)
        .await?
        .ok_or("plan")?;
    let dest = approved.tracks()[0].destination.clone();
    Connection::open(&db)?.execute_batch("CREATE TRIGGER reject_insert BEFORE INSERT ON items BEGIN SELECT RAISE(ABORT,'fault'); END;")?;
    assert!(ImportExecutor::new(&mut lib).execute(approved).is_err());
    for _ in 0..2 {
        assert!(lib.recover_pending()?.unresolved.is_empty());
        assert!(!dest.is_symlink());
        assert!(file.is_file());
    }
    Ok(())
}

#[test]
fn credit_edit_preserves_dates_genres_positions_and_ids() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let file = root.join("track.flac");
    let config = root.join("config.toml");
    std::fs::write(&config, "[library]\ndatabase='db'\ndirectory='music'\n")?;
    track(&file, RELEASE)?;
    let before = rsbts::tags::read_tags(&file)?;
    let mut library = Library::open(&root.join("db"))?;
    library.import_migrated_groups(&[(None, vec![before.clone()])])?;
    library.verify_items(&Query::all(), root)?;
    drop(library);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_rsbts"))
        .arg("--config")
        .arg(config)
        .args([
            "tag-project",
            "1",
            "--title",
            "Second",
            "--artist",
            "Björk",
            "--album",
            "Test",
            "--album-artist",
            "Björk",
            "--yes",
        ])
        .output()?;
    assert!(output.status.success(), "{output:?}");
    let after = rsbts::tags::read_tags(&file)?;
    assert_eq!(after.title, "Second");
    assert_eq!(after.extended.date, before.extended.date);
    assert_eq!(after.extended.external_ids, before.extended.external_ids);
    assert_eq!(after.genre, before.genre);
    assert_eq!(after.track, before.track);
    assert_eq!(after.extended.label, before.extended.label);
    Ok(())
}

#[test]
fn same_item_number_and_file_in_another_catalog_are_not_authority() -> TestResult {
    use rsbts::write::{TagWriteExecutor, TagWritePlan};
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let file = root.join("track.flac");
    track(&file, RELEASE)?;
    let item = rsbts::tags::read_tags(&file)?;
    let build = |name: &str| -> Result<Library, Box<dyn std::error::Error>> {
        let mut lib = Library::open(&root.join(name))?;
        lib.import_migrated_groups(&[(None, vec![item.clone()])])?;
        lib.verify_items(&Query::all(), root)?;
        Ok(lib)
    };
    let first = build("first.db")?;
    let mut second = build("second.db")?;
    let plan = TagWritePlan::build(&first, &Query::all())?;
    let before = std::fs::read(&file)?;
    let report = TagWriteExecutor::new(&mut second).execute(plan);
    assert_eq!(report.written, 0);
    assert_eq!(std::fs::read(file)?, before);
    Ok(())
}

#[test]
fn duplicate_native_titles_and_albums_block_rewrites() -> TestResult {
    let tmp = tempfile::tempdir()?;
    for key in ["TITLE", "ALBUM"] {
        let path = tmp.path().join("track.flac");
        std::fs::copy("tests/fixtures/formats/flac.flac", &path)?;
        let mut tags = VorbisComments::default();
        tags.push(key.into(), "First".into());
        tags.push(key.into(), "Other".into());
        tags.save_to_path(&path, WriteOptions::new())?;
        assert!(rsbts::tags::read_tag_snapshot(&path).is_err(), "{key}");
    }
    Ok(())
}
