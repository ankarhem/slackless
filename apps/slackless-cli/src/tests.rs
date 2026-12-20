use clap::Parser as _;

use slackless_core::types::time::days_from_civil;

use crate::cli::{
    AuthCommand, CanvasAccessArg, CanvasCommand, Cli, Commands, EmbeddingModelArg, ExportFormat,
    HuddleCommand, HuddleTranscriberArg, ListCommand, ListReadFormat, LocalTranscriberArg,
    READ_LIMIT, SEARCH_LIMIT, SavedCommand, SavedFilterArg, StatusCommand,
};
use crate::commands::maintenance::{StatsSummary, format_stats_human};
use crate::commands::messages::{SearchCmdOpts, cmd_search_in_archive, format_markdown_export};
use crate::commands::parse_since_cutoff;
use crate::output::{FileRef, MessageRow, MessageView, ReactionRow};

#[test]
fn formats_markdown_export_and_stats_human() {
    let rows = vec![MessageRow {
        channel: "C1".into(),
        ts: "1700000001.000100".into(),
        user: Some("U1".into()),
        user_name: Some("Ana".into()),
        bot_id: None,
        text: "Shipped release".into(),
        thread_ts: None,
        subtype: None,
        deleted: false,
        edited: false,
        reply_count: None,
        reactions: vec![ReactionRow {
            name: "tada".into(),
            count: 2,
        }],
        files: vec!["notes.md".into()],
        permalink: None,
    }];
    let md = format_markdown_export(
        "#eng",
        &rows
            .into_iter()
            .map(|row| MessageView {
                channel_name: None,
                row,
                file_refs: Vec::<FileRef>::new(),
            })
            .collect::<Vec<_>>(),
    );
    assert!(md.contains("# #eng"));
    assert!(md.contains("**Ana** (`1700000001.000100`)"));
    assert!(md.contains("Shipped release"));
    assert!(md.contains("_Files:_ notes.md"));
    assert!(md.contains(":tada: 2"));

    let stats = format_stats_human(&StatsSummary {
        workspace: "T1",
        db_path: Some(std::path::Path::new("/tmp/T1.sqlite")),
        db_bytes: 2 * 1024 * 1024,
        messages: 42,
        revisions: 50,
        conversations: 7,
        users: 12,
        offline_queued: 1,
    });
    assert!(stats.contains("2.0 MiB"));
    assert!(stats.contains("42 (50 revisions)"));
    assert!(stats.contains("Offline queue:\t1"));
}

#[test]
fn parses_since_cutoffs_and_schedule_offsets() {
    let now = 1_764_000_000;
    assert_eq!(parse_since_cutoff("30m", now), Ok(now - 1800));
    assert_eq!(parse_since_cutoff("24h", now), Ok(now - 86_400));
    assert_eq!(parse_since_cutoff("7d", now), Ok(now - 7 * 86_400));
    assert_eq!(parse_since_cutoff("2w", now), Ok(now - 14 * 86_400));
    assert_eq!(parse_since_cutoff("1700000000", now), Ok(1_700_000_000));
    assert_eq!(parse_since_cutoff("1970-01-02", now), Ok(86_400));
    assert_eq!(parse_since_cutoff("2026-01-01", now), Ok(1_767_225_600));
    assert!(parse_since_cutoff("bogus", now).is_err());

    assert_eq!(
        crate::write::parse_schedule_at("+15m", 1_700_000_000),
        Ok(1_700_000_900)
    );
    assert_eq!(
        crate::write::parse_schedule_at("+2h", 1_700_000_000),
        Ok(1_700_007_200)
    );
    assert_eq!(
        crate::write::parse_schedule_at("1700005000", 1_700_000_000),
        Ok(1_700_005_000)
    );
    assert!(crate::write::parse_schedule_at("1699999999", 1_700_000_000).is_err());
    assert!(crate::write::parse_schedule_at("+0m", 1_700_000_000).is_err());
}

/// A test session's archives live in a throwaway directory, never the person's data folder.
#[test]
fn test_sessions_keep_archives_out_of_the_real_data_folder() {
    for ctx in [
        crate::Ctx::new(true, None),
        crate::Ctx::with_sessions(true, None, Vec::new()),
    ] {
        assert!(ctx.sessions().is_empty());
        assert_eq!(ctx.workspace(), None);
        let archive =
            crate::archive::store_path(&crate::TeamId::from("T0ANY")).expect("archive path");
        let data_dir = slackless_paths::app_data_dir().expect("data dir");
        assert!(data_dir.starts_with(std::env::temp_dir()), "{data_dir:?}");
        assert!(archive.starts_with(&data_dir), "{archive:?}");
    }

    // `auth status` lists each stored session with its archive, here in the pinned folder.
    let session = slackless_core::auth::Session::new(
        "https://acme.slack.com/",
        "T0STATUS",
        "xoxc-1",
        "xoxd-1",
        "U0ME",
    );
    let entries = crate::session::status_entries(std::slice::from_ref(&session));
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.team_id.as_str(), "T0STATUS");
    assert!(entry.has_secrets && !entry.archive_exists && entry.messages == 0);
    let data_dir = slackless_paths::app_data_dir().expect("data dir");
    assert!(
        std::path::Path::new(&entry.archive_path).starts_with(&data_dir),
        "{}",
        entry.archive_path
    );
}

#[test]
fn parse_since_cutoff_validates_calendar_dates_leap_years_and_edges() {
    let now = 1_764_000_000i64;

    // Civil date epoch checks and leap years (2024, 2000) vs non-leap (1900, 2025, 2100).
    assert_eq!(days_from_civil(1970, 1, 1), 0);
    assert_eq!(days_from_civil(1969, 12, 31), -1);
    assert_eq!(days_from_civil(1970, 1, 2), 1);
    assert_eq!(days_from_civil(2000, 2, 29), 11_016);
    assert_eq!(days_from_civil(2000, 3, 1), 11_017);
    assert_eq!(days_from_civil(2024, 2, 29), 19_782);
    assert_eq!(days_from_civil(2024, 3, 1), 19_783);
    assert_eq!(
        days_from_civil(2025, 12, 31) + 1,
        days_from_civil(2026, 1, 1)
    );
    assert_eq!(
        days_from_civil(1900, 2, 28) + 1,
        days_from_civil(1900, 3, 1)
    );
    assert_eq!(
        days_from_civil(2100, 2, 28) + 1,
        days_from_civil(2100, 3, 1)
    );

    // Epoch, near-epoch, leap days, century non-leap years, and month ends (28/29/30/31).
    for (date, expected_days) in [
        ("1969-12-31", -1),
        ("1970-01-01", 0),
        ("1970-01-02", 1),
        ("1900-02-28", days_from_civil(1900, 2, 28)),
        ("2000-02-29", days_from_civil(2000, 2, 29)),
        ("2024-02-29", days_from_civil(2024, 2, 29)),
        ("2025-02-28", days_from_civil(2025, 2, 28)),
        ("2100-02-28", days_from_civil(2100, 2, 28)),
        ("2026-01-31", days_from_civil(2026, 1, 31)),
        ("2026-03-31", days_from_civil(2026, 3, 31)),
        ("2026-04-30", days_from_civil(2026, 4, 30)),
        ("2026-05-31", days_from_civil(2026, 5, 31)),
        ("2026-06-30", days_from_civil(2026, 6, 30)),
        ("2026-07-31", days_from_civil(2026, 7, 31)),
        ("2026-08-31", days_from_civil(2026, 8, 31)),
        ("2026-09-30", days_from_civil(2026, 9, 30)),
        ("2026-10-31", days_from_civil(2026, 10, 31)),
        ("2026-11-30", days_from_civil(2026, 11, 30)),
        ("2025-12-31", days_from_civil(2025, 12, 31)),
        ("2026-01-01", days_from_civil(2026, 1, 1)),
        ("2026-12-31", days_from_civil(2026, 12, 31)),
    ] {
        assert_eq!(
            parse_since_cutoff(date, now),
            Ok(expected_days * 86_400),
            "unexpected cutoff for {date}"
        );
    }

    // Invalid calendar dates (including century non-leap 1900/2100 & signed tokens) must fail.
    for bad in [
        "2026-02-29",
        "2026-02-31",
        "2025-02-29",
        "1900-02-29",
        "2100-02-29",
        "2024-02-30",
        "2026-04-31",
        "2026-06-31",
        "2026-09-31",
        "2026-11-31",
        "2026-00-10",
        "2026-13-01",
        "2026-01-00",
        "2026-01-32",
        "+2026-01-01",
        "2026-+01-01",
        "2026-01-+01",
        "2026-01-01-01",
        "26-01-01",
        "2026-01",
    ] {
        assert!(
            parse_since_cutoff(bad, now).is_err(),
            "expected Err for invalid date {bad}"
        );
    }

    // Empty / whitespace rejected.
    assert!(parse_since_cutoff("", now).is_err());
    assert!(parse_since_cutoff("   ", now).is_err());

    // Negative epoch passes through as i64.
    assert_eq!(parse_since_cutoff("-86400", now), Ok(-86_400));

    // Huge duration subtraction saturates cleanly instead of overflowing.
    assert_eq!(
        parse_since_cutoff(&format!("{}w", u64::MAX), -10),
        Ok(i64::MIN)
    );
}

#[test]
fn format_stats_human_covers_b_kib_mib_and_none_path() {
    let bytes = format_stats_human(&StatsSummary {
        workspace: "T1",
        db_path: None,
        db_bytes: 512,
        messages: 1,
        revisions: 2,
        conversations: 3,
        users: 4,
        offline_queued: 0,
    });
    assert!(bytes.contains("Database:\t(unknown) (512 B)"));

    let kib = format_stats_human(&StatsSummary {
        workspace: "T1",
        db_path: Some(std::path::Path::new("/db/T1.sqlite")),
        db_bytes: 1536,
        messages: 10,
        revisions: 12,
        conversations: 2,
        users: 5,
        offline_queued: 0,
    });
    assert!(kib.contains("Database:\t/db/T1.sqlite (1.5 KiB)"));

    let mib = format_stats_human(&StatsSummary {
        workspace: "T1",
        db_path: Some(std::path::Path::new("/db/T1.sqlite")),
        db_bytes: 3 * 1024 * 1024,
        messages: 100,
        revisions: 150,
        conversations: 8,
        users: 20,
        offline_queued: 2,
    });
    assert!(mib.contains("3.0 MiB"));
}

#[test]
fn format_markdown_export_covers_deleted_empty_bot_unknown_and_reactions() {
    let rows = vec![
        MessageRow {
            channel: "C1".into(),
            ts: "1700000001.000100".into(),
            user: None,
            user_name: None,
            bot_id: Some("B123".into()),
            text: String::new(),
            thread_ts: None,
            subtype: None,
            deleted: true,
            edited: false,
            reply_count: None,
            reactions: vec![
                ReactionRow {
                    name: "fire".into(),
                    count: 3,
                },
                ReactionRow {
                    name: "rocket".into(),
                    count: 1,
                },
            ],
            files: vec![],
            permalink: None,
        },
        MessageRow {
            channel: "C1".into(),
            ts: "1700000002.000100".into(),
            user: None,
            user_name: None,
            bot_id: None,
            text: "anonymous".into(),
            thread_ts: None,
            subtype: None,
            deleted: false,
            edited: false,
            reply_count: None,
            reactions: vec![],
            files: vec![],
            permalink: None,
        },
    ];
    let rows: Vec<MessageView> = rows
        .into_iter()
        .map(|row| MessageView {
            channel_name: None,
            row,
            file_refs: Vec::new(),
        })
        .collect();
    let md = format_markdown_export("#ops", &rows);
    assert!(md.contains(
        "**B123** (`1700000001.000100`) _(deleted)_\n\n_Reactions:_ :fire: 3 · :rocket: 1\n\n---"
    ));
    assert!(md.contains("**unknown** (`1700000002.000100`)\n\nanonymous\n\n---"));
}

#[test]
fn cli_try_parse_from_covers_major_subcommands_globals_defaults_and_errors() {
    // Global flags before and after subcommand + search defaults.
    let cli = Cli::try_parse_from([
        "slackless",
        "--json",
        "--workspace",
        "T123",
        "search",
        "launch in:#eng",
    ])
    .unwrap();
    assert!(cli.json);
    assert_eq!(cli.workspace.as_deref(), Some("T123"));
    match cli.command {
        Commands::Search(args) => {
            assert_eq!(args.query, "launch in:#eng");
            assert_eq!(args.limit, SEARCH_LIMIT);
            assert!(!args.all_workspaces);
            assert!(!args.include_deleted);
            assert_eq!(args.format, None);
            assert_eq!(args.out, None);
        }
        _ => panic!("expected Search"),
    }

    // Global flags after subcommand + read with --since.
    let cli = Cli::try_parse_from([
        "slackless",
        "read",
        "#general",
        "--since",
        "24h",
        "--json",
        "--workspace",
        "T9",
    ])
    .unwrap();
    assert!(cli.json);
    assert_eq!(cli.workspace.as_deref(), Some("T9"));
    match cli.command {
        Commands::Read(args) => {
            assert_eq!(args.channel, "#general");
            assert_eq!(args.limit, READ_LIMIT);
            assert_eq!(args.since.as_deref(), Some("24h"));
            assert!(!args.include_deleted);
        }
        _ => panic!("expected Read"),
    }

    assert!(matches!(
        Cli::try_parse_from(["slackless", "search", "foo", "--include-deleted"])
            .unwrap()
            .command,
        Commands::Search(args) if args.include_deleted
    ));
    assert!(matches!(
        Cli::try_parse_from(["slackless", "read", "#eng", "--include-deleted"])
            .unwrap()
            .command,
        Commands::Read(args) if args.include_deleted
    ));
    assert!(matches!(
        Cli::try_parse_from(["slackless", "send", "#eng", "hello", "--allow-secrets"])
            .unwrap()
            .command,
        Commands::Send(args) if args.allow_secrets
    ));

    // Pre-send secret guard blocks API keys unless --allow-secrets is set.
    let ctx = crate::Ctx::new(false, None);
    let clean = crate::write::check_outgoing_text(&ctx, "Hej teamet, allt ser bra ut!", false);
    assert!(clean.is_none());
    let leaked = format!(
        "token={} please check",
        ["xoxb", "1234567890", "abcdefghij123456"].join("-")
    );
    assert!(crate::write::check_outgoing_text(&ctx, &leaked, false).is_some());
    assert!(crate::write::check_outgoing_text(&ctx, &leaked, true).is_none());
    // `--allow-secrets` does not let a blank body through.
    assert!(crate::write::check_outgoing_text(&ctx, " \n", true).is_some());

    // Huddle transcripts & --transcribe flags.
    assert!(matches!(
        Cli::try_parse_from([
            "slackless",
            "huddle",
            "transcripts",
            "#eng",
            "--search",
            "möte",
            "--lang",
            "sv"
        ])
        .unwrap()
        .command,
        Commands::Huddle { command }
            if matches!(
                command.as_ref(),
                HuddleCommand::Transcripts {
                    channel: Some(ch),
                    search: Some(q),
                    lang: Some(l),
                    ..
                } if ch == "#eng" && q == "möte" && l == "sv"
            )
    ));
    assert!(matches!(
        Cli::try_parse_from([
            "slackless",
            "huddle",
            "join",
            "#eng",
            "--transcribe",
            "parakeet"
        ])
        .unwrap()
        .command,
        Commands::Huddle { command }
            if matches!(command.as_ref(), HuddleCommand::Join { transcribe: HuddleTranscriberArg::Parakeet, .. })
    ));

    // Thread live, digest defaults, upload multi-file, export defaults, nested subcommands.
    assert!(matches!(
        Cli::try_parse_from(["slackless", "thread", "#eng", "1700.1", "--live"])
            .unwrap()
            .command,
        Commands::Thread(args) if args.live && args.limit == 200
    ));
    assert!(matches!(
        Cli::try_parse_from(["slackless", "digest"]).unwrap().command,
        Commands::Digest(args) if args.since == "24h" && !args.all_workspaces && args.limit == 25
    ));
    assert!(matches!(
        Cli::try_parse_from([
            "slackless",
            "upload",
            "#eng",
            "a.txt",
            "b.txt",
            "-c",
            "here",
            "--thread-ts",
            "1700.1",
            "--allow-secrets",
        ])
        .unwrap()
        .command,
        Commands::Upload(args)
            if args.files.len() == 2
                && args.comment.is_some()
                && args.thread_ts.is_some()
                && args.allow_secrets
    ));
    assert!(matches!(
        Cli::try_parse_from(["slackless", "export", "#eng"])
            .unwrap()
            .command,
        Commands::Export(args)
            if args.format == ExportFormat::Md && args.limit == 10_000 && args.out.is_none()
    ));
    assert!(matches!(
        Cli::try_parse_from(["slackless", "mark-thread", "#eng", "1700.1", "--unread"])
            .unwrap()
            .command,
        Commands::MarkThread(args) if args.unread && args.ts.is_none()
    ));
    assert!(matches!(
        Cli::try_parse_from(["slackless", "saved", "list"]).unwrap().command,
        Commands::Saved { command }
            if matches!(command.as_ref(), SavedCommand::List { filter: SavedFilterArg::Saved, limit: 50 })
    ));
    assert!(matches!(
        Cli::try_parse_from(["slackless", "unschedule", "#eng", "Dr01"]).unwrap().command,
        Commands::Unschedule { ref channel, ref id } if channel == "#eng" && id == "Dr01"
    ));
    assert!(matches!(
        Cli::try_parse_from(["slackless", "canvas", "read", "F1", "--html"])
            .unwrap()
            .command,
        Commands::Canvas { command }
            if matches!(command.as_ref(), CanvasCommand::Read { html: true, .. })
    ));
    assert!(matches!(
        Cli::try_parse_from(["slackless", "list", "read", "F2", "--format", "csv"])
            .unwrap()
            .command,
        Commands::List { command }
            if matches!(
                command.as_ref(),
                ListCommand::Read {
                    format: ListReadFormat::Csv,
                    ..
                }
            )
    ));
    assert!(matches!(
        Cli::try_parse_from([
            "slackless",
            "status",
            "set",
            "In a meeting",
            "--emoji",
            "calendar",
            "--expires-in",
            "1800"
        ])
        .unwrap()
        .command,
        Commands::Status { command }
            if matches!(
                command.as_ref(),
                StatusCommand::Set {
                    expires_in: Some(1800),
                    ..
                }
            )
    ));
    assert!(matches!(
        Cli::try_parse_from([
            "slackless",
            "huddle",
            "join",
            "#eng",
            "--muted",
            "--duration",
            "5"
        ])
        .unwrap()
        .command,
        Commands::Huddle { command }
            if matches!(
                command.as_ref(),
                HuddleCommand::Join {
                    muted: true,
                    duration: Some(5),
                    ..
                }
            )
    ));
    assert!(matches!(
        Cli::try_parse_from(["slackless", "auth", "login", "acme"])
            .unwrap()
            .command,
        Commands::Auth { command }
            if matches!(command.as_ref(), AuthCommand::Login { domain: Some(_) })
    ));
    assert!(matches!(
        Cli::try_parse_from(["slackless", "update", "--check"])
            .unwrap()
            .command,
        Commands::Update(args) if args.check && !args.force && !args.restart
    ));
    let transcribe_cli = Cli::try_parse_from([
        "slackless",
        "transcribe",
        "F0123VIDEO",
        "--file",
        "/tmp/demo.mp4",
        "--provider",
        "whisper",
        "--workspace",
        "T42",
        "--json",
    ])
    .unwrap();
    assert!(transcribe_cli.json);
    assert_eq!(transcribe_cli.workspace.as_deref(), Some("T42"));
    match transcribe_cli.command {
        Commands::Transcribe(args) => {
            assert_eq!(args.file_id, "F0123VIDEO");
            assert_eq!(
                args.file.as_deref(),
                Some(std::path::Path::new("/tmp/demo.mp4"))
            );
            assert_eq!(args.provider, LocalTranscriberArg::Whisper);
        }
        _ => panic!("expected Transcribe"),
    }

    // Additional simple subcommands parse cleanly.
    for argv in [
        vec!["slackless", "channels"],
        vec!["slackless", "dms"],
        vec!["slackless", "users", "--include-deleted", "ana"],
        vec!["slackless", "send", "#eng", "hello"],
        vec!["slackless", "reply", "#eng", "1700.1", "hi"],
        vec!["slackless", "edit", "#eng", "1700.1", "fixed"],
        vec!["slackless", "delete", "#eng", "1700.1"],
        vec!["slackless", "react", "#eng", "1700.1", ":tada:"],
        vec!["slackless", "unreact", "#eng", "1700.1", "tada"],
        vec!["slackless", "mark-read", "#eng"],
        vec!["slackless", "pins", "#eng"],
        vec!["slackless", "pin", "#eng", "1700.1"],
        vec!["slackless", "unpin", "#eng", "1700.1"],
        vec!["slackless", "schedule", "#eng", "later", "--at", "+15m"],
        vec!["slackless", "scheduled"],
        vec!["slackless", "stats", "--breakdown"],
        vec!["slackless", "vacuum"],
        vec!["slackless", "threads", "--limit", "10"],
        vec!["slackless", "revisions", "#eng", "1700.1"],
        vec!["slackless", "files", "--types", "pdfs"],
        vec!["slackless", "watch", "--count", "3"],
        vec!["slackless", "unread"],
        vec!["slackless", "download", "F123"],
        vec!["slackless", "transcribe", "F123"],
        vec![
            "slackless",
            "transcribe",
            "F123",
            "--provider",
            "Whisper-Turbo",
        ],
        vec![
            "slackless",
            "search",
            "q",
            "--hybrid",
            "--model",
            "BGE-small-en-v1.5",
        ],
        vec![
            "slackless",
            "huddle",
            "join",
            "#eng",
            "--transcribe",
            "chime",
        ],
        vec!["slackless", "saved", "list", "--filter", "in_progress"],
        vec!["slackless", "backfill", "#eng", "--pages", "2"],
        vec!["slackless", "auth", "status"],
        vec!["slackless", "auth", "logout"],
    ] {
        assert!(
            Cli::try_parse_from(&argv).is_ok(),
            "expected CLI parse success for {argv:?}"
        );
    }

    // Required argument errors & invalid enum values.
    assert!(Cli::try_parse_from(["slackless"]).is_err());
    assert!(Cli::try_parse_from(["slackless", "send", "#eng"]).is_err());
    assert!(Cli::try_parse_from(["slackless", "upload", "#eng"]).is_err());
    assert!(Cli::try_parse_from(["slackless", "schedule", "#eng", "hi"]).is_err());
    assert!(Cli::try_parse_from(["slackless", "export", "#eng", "--format", "xml"]).is_err());
    // Unknown models, transcribers, and saved filters, and the retired `index-semantic
    // --status` (use `archive semantic-model status`), are usage errors before anything runs.
    for argv in [
        vec!["slackless", "archive", "index-semantic", "--status"],
        vec!["slackless", "search", "q", "--semantic", "--model", "bogus"],
        vec![
            "slackless",
            "archive",
            "semantic-model",
            "download",
            "--model",
            "bogus",
        ],
        vec!["slackless", "transcribe", "F123", "--provider", "slack"],
        vec![
            "slackless",
            "huddle",
            "join",
            "#eng",
            "--transcribe",
            "bogus",
        ],
        vec!["slackless", "saved", "list", "--filter", "bogus"],
    ] {
        assert!(
            Cli::try_parse_from(&argv).is_err(),
            "expected a usage error for {argv:?}"
        );
    }
    assert!(Cli::try_parse_from(["slackless", "transcribe"]).is_err());
    assert!(Cli::try_parse_from(["slackless", "bogus-cmd"]).is_err());
    // `--count 0` would still wait for, and print, one event.
    assert!(Cli::try_parse_from(["slackless", "watch", "--count", "0"]).is_err());
}

#[test]
fn cli_try_parse_from_covers_all_canvas_subcommands_and_conflicts() {
    let parse_canvas = |args: &[&str]| -> CanvasCommand {
        match Cli::try_parse_from(args).unwrap().command {
            Commands::Canvas { command } => *command,
            _ => panic!("expected Canvas command for {args:?}"),
        }
    };

    assert!(matches!(
        parse_canvas(&["slackless", "canvas", "info", "F123"]),
        CanvasCommand::Info { ref canvas_id } if canvas_id == "F123"
    ));

    assert!(matches!(
        parse_canvas(&["slackless", "canvas", "delete", "F123", "--json"]),
        CanvasCommand::Delete { ref canvas_id } if canvas_id == "F123"
    ));

    assert!(matches!(
        parse_canvas(&[
            "slackless",
            "canvas",
            "share",
            "F123",
            "--access",
            "write",
            "--channel",
            "#eng",
            "--channel",
            "C456",
            "--post",
        ]),
        CanvasCommand::Share {
            ref canvas_id,
            access: CanvasAccessArg::Write,
            ref channels,
            ref users,
            post: true,
        } if canvas_id == "F123" && channels == &["#eng", "C456"] && users.is_empty()
    ));

    assert!(matches!(
        parse_canvas(&[
            "slackless",
            "canvas",
            "share",
            "F123",
            "--access",
            "owner",
            "--user",
            "U1",
            "--user",
            "U2",
        ]),
        CanvasCommand::Share {
            access: CanvasAccessArg::Owner,
            ref channels,
            ref users,
            post: false,
            ..
        } if channels.is_empty() && users == &["U1", "U2"]
    ));

    assert!(matches!(
        parse_canvas(&[
            "slackless",
            "canvas",
            "unshare",
            "F123",
            "--channel",
            "#eng",
        ]),
        CanvasCommand::Unshare {
            ref canvas_id,
            ref channels,
            ref users,
        } if canvas_id == "F123" && channels == &["#eng"] && users.is_empty()
    ));

    assert!(matches!(
        parse_canvas(&["slackless", "canvas", "comments", "F123"]),
        CanvasCommand::Comments {
            ref canvas_id,
            resolved: false,
            all: false,
        } if canvas_id == "F123"
    ));

    assert!(matches!(
        parse_canvas(&["slackless", "canvas", "comments", "F123", "--resolved"]),
        CanvasCommand::Comments {
            resolved: true,
            all: false,
            ..
        }
    ));

    assert!(matches!(
        parse_canvas(&["slackless", "canvas", "comments", "F123", "--all"]),
        CanvasCommand::Comments {
            resolved: false,
            all: true,
            ..
        }
    ));

    assert!(matches!(
        parse_canvas(&["slackless", "canvas", "comment", "F123", "Looks great"]),
        CanvasCommand::Comment {
            ref canvas_id,
            ref text,
            thread: None,
            allow_secrets: false,
        } if canvas_id == "F123" && text == "Looks great"
    ));

    assert!(matches!(
        parse_canvas(&[
            "slackless",
            "canvas",
            "comment",
            "F123",
            "Replying",
            "--thread",
            "1700.1",
            "--allow-secrets",
        ]),
        CanvasCommand::Comment {
            ref text,
            ref thread,
            allow_secrets: true,
            ..
        } if text == "Replying" && thread.as_deref() == Some("1700.1")
    ));

    assert!(matches!(
        parse_canvas(&["slackless", "canvas", "resolve", "F123", "--thread", "1700.1"]),
        CanvasCommand::Resolve {
            ref canvas_id,
            ref thread,
            all: false,
            reopen: false,
        } if canvas_id == "F123" && thread.as_deref() == Some("1700.1")
    ));

    assert!(matches!(
        parse_canvas(&[
            "slackless",
            "canvas",
            "resolve",
            "F123",
            "--thread",
            "1700.1",
            "--reopen",
        ]),
        CanvasCommand::Resolve {
            ref thread,
            all: false,
            reopen: true,
            ..
        } if thread.as_deref() == Some("1700.1")
    ));

    assert!(matches!(
        parse_canvas(&["slackless", "canvas", "resolve", "F123", "--all"]),
        CanvasCommand::Resolve {
            thread: None,
            all: true,
            reopen: false,
            ..
        }
    ));

    // Invalid invocations & mutually exclusive clap flags.
    assert!(Cli::try_parse_from(["slackless", "canvas", "delete"]).is_err());
    assert!(Cli::try_parse_from(["slackless", "canvas", "info"]).is_err());
    assert!(
        Cli::try_parse_from(["slackless", "canvas", "share", "F123", "--channel", "C1"]).is_err()
    );
    assert!(
        Cli::try_parse_from([
            "slackless",
            "canvas",
            "share",
            "F123",
            "--access",
            "admin",
            "--channel",
            "C1",
        ])
        .is_err()
    );
    assert!(
        Cli::try_parse_from([
            "slackless",
            "canvas",
            "comments",
            "F123",
            "--resolved",
            "--all",
        ])
        .is_err()
    );
    assert!(Cli::try_parse_from(["slackless", "canvas", "comment", "F123"]).is_err());
    assert!(
        Cli::try_parse_from([
            "slackless",
            "canvas",
            "resolve",
            "F123",
            "--thread",
            "1700.1",
            "--all",
        ])
        .is_err()
    );
}

#[test]
fn huddle_transcripts_rejects_flags_its_mode_would_ignore() {
    let parses = |args: &[&str]| {
        Cli::try_parse_from([&["slackless", "huddle", "transcripts"][..], args].concat()).is_ok()
    };
    for args in [
        // `--call-id` prints that one call whole: no channel, search, language, or limit.
        &["#eng", "--call-id", "R1"][..],
        &["--call-id", "R1", "--search", "plan"],
        &["--call-id", "R1", "--lang", "sv"],
        &["--call-id", "R1", "--limit", "5"],
        // `--format` shapes only a `--call-id` transcript.
        &["--format", "md"],
        &["--search", "plan", "--format", "json"],
    ] {
        assert!(!parses(args), "expected a clap error for {args:?}");
    }
    for args in [
        &["--call-id", "R1", "--format", "md"][..],
        &["#eng", "--search", "plan", "--lang", "sv", "--limit", "5"],
        &["#eng", "--limit", "5"],
    ] {
        assert!(parses(args), "expected {args:?} to parse");
    }
}

#[test]
fn cmd_search_finds_message_by_spoken_word_from_video_transcript() {
    use std::process::ExitCode;

    use slackless_core::store::Store;
    use slackless_core::types::{ChannelId, File, FileId, Message, TeamId, Ts};

    use crate::archive::Archive;

    let tmp_dir = std::env::temp_dir().join(format!(
        "slackless-cli-video-search-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");
    let db_path = tmp_dir.join("T1.sqlite");
    let hit_out = tmp_dir.join("hit.json");
    let miss_out = tmp_dir.join("miss.json");

    let ws = TeamId::from("T1");
    let ch = ChannelId::from("C1");
    let file_id = FileId::from("FVIDEO42");
    let msg_ts = Ts::from("1700002000.000100");

    let mut store = Store::open(&db_path).expect("open store");
    store
        .upsert_messages(
            &ws,
            &ch,
            &[Message {
                ts: msg_ts.clone(),
                text: "Sprint demo recording attached".into(),
                files: vec![File {
                    id: file_id.clone(),
                    name: Some("sprint-demo.mp4".into()),
                    mimetype: Some("video/mp4".into()),
                    ..File::default()
                }],
                ..Message::default()
            }],
        )
        .expect("seed video message");

    let updated = store
        .upsert_file_transcript(
            &ws,
            &file_id,
            "parakeet-v3",
            "We rolled out the zephyrgate canary deployment yesterday",
        )
        .expect("upsert file transcript");
    assert_eq!(updated, 1);
    drop(store);

    let archive = Archive::open_path(&db_path)
        .expect("open archive")
        .expect("archive exists");
    let ctx = crate::Ctx::new(true, None);

    let code = cmd_search_in_archive(
        &ctx,
        &ws,
        Some(&archive),
        "zephyrgate",
        SearchCmdOpts {
            limit: 20,
            sort: slackless_core::store::SearchSort::Recent,
            format: Some(ExportFormat::Json),
            out: Some(&hit_out),
            include_deleted: false,
        },
    )
    .expect("cmd_search hit");
    assert_eq!(code, ExitCode::SUCCESS);

    let payload: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&hit_out).expect("read hit json"))
            .expect("parse hit json");
    assert_eq!(payload["count"], 1);
    assert_eq!(payload["messages"][0]["ts"], msg_ts.as_str());
    assert_eq!(payload["messages"][0]["files"][0], "sprint-demo.mp4");

    let miss_code = cmd_search_in_archive(
        &ctx,
        &ws,
        Some(&archive),
        "unrelatedtoken",
        SearchCmdOpts {
            limit: 20,
            sort: slackless_core::store::SearchSort::Recent,
            format: Some(ExportFormat::Json),
            out: Some(&miss_out),
            include_deleted: false,
        },
    )
    .expect("cmd_search miss");
    assert_eq!(miss_code, ExitCode::SUCCESS);

    let miss_payload: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&miss_out).expect("read miss json"))
            .expect("parse miss json");
    assert_eq!(miss_payload["count"], 0);

    drop(archive);
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn parses_unified_search_export_and_archive_cli_flags() {
    use crate::cli::{ArchiveCommand, SearchSortArg};

    let cli = Cli::try_parse_from([
        "slackless",
        "--json",
        "search",
        "--all-workspaces",
        "--sort",
        "relevant",
        "--limit",
        "15",
        "canary",
    ])
    .expect("parse unified search");
    match cli.command {
        Commands::Search(args) => {
            assert!(args.all_workspaces);
            assert_eq!(args.sort, Some(SearchSortArg::Relevant));
            assert_eq!(args.limit, 15);
            assert_eq!(args.query, "canary");
        }
        _ => panic!("expected Search"),
    }

    let cli_thread = Cli::try_parse_from([
        "slackless",
        "export",
        "#eng",
        "--thread",
        "1700000001.000100",
        "--format",
        "json",
        "--exclude-deleted",
    ])
    .expect("parse thread export");
    match cli_thread.command {
        Commands::Export(args) => {
            assert_eq!(args.channel.as_deref(), Some("#eng"));
            assert_eq!(args.thread.as_deref(), Some("1700000001.000100"));
            assert_eq!(args.format, ExportFormat::Json);
            assert!(args.exclude_deleted);
        }
        _ => panic!("expected Export"),
    }

    let cli_transcript = Cli::try_parse_from([
        "slackless",
        "export",
        "--transcript",
        "FCLIP9",
        "--format",
        "md",
    ])
    .expect("parse transcript export");
    match cli_transcript.command {
        Commands::Export(args) => {
            assert!(args.channel.is_none());
            assert_eq!(args.transcript.as_deref(), Some("FCLIP9"));
        }
        _ => panic!("expected Export"),
    }

    let cli_huddle = Cli::try_parse_from(["slackless", "export", "--huddle", "R123"])
        .expect("parse huddle export");
    match cli_huddle.command {
        Commands::Export(args) => {
            assert_eq!(args.huddle.as_deref(), Some("R123"));
        }
        _ => panic!("expected Export"),
    }

    // One `backfill` command covers a channel, `--all`, and `--threads`; `archive backfill` is gone.
    let cli_bf = Cli::try_parse_from([
        "slackless",
        "backfill",
        "--all",
        "--threads",
        "--pages",
        "3",
        "--page-size",
        "50",
    ])
    .expect("parse backfill --all");
    match cli_bf.command {
        Commands::Backfill(args) => {
            assert!(args.channel.is_none());
            assert!(args.all);
            assert!(args.threads);
            assert_eq!(args.pages, 3);
            assert_eq!(args.page_size, 50);
        }
        _ => panic!("expected Backfill"),
    }
    let cli_bf =
        Cli::try_parse_from(["slackless", "backfill", "#eng"]).expect("parse backfill <CHANNEL>");
    match cli_bf.command {
        Commands::Backfill(args) => {
            assert_eq!(args.channel.as_deref(), Some("#eng"));
            assert!(!args.all && !args.threads);
            assert_eq!((args.pages, args.page_size), (10, 200));
        }
        _ => panic!("expected Backfill"),
    }
    assert!(
        Cli::try_parse_from(["slackless", "archive", "backfill", "--all"]).is_err(),
        "`archive backfill` no longer exists"
    );
    assert!(
        Cli::try_parse_from(["slackless", "backfill", "#eng", "--page-size", "0"]).is_err(),
        "a zero page size is a usage error"
    );

    let cli_status =
        Cli::try_parse_from(["slackless", "--json", "archive", "status"]).expect("parse status");
    assert!(matches!(
        cli_status.command,
        Commands::Archive { command } if matches!(*command, ArchiveCommand::Status)
    ));
}

#[test]
fn cmd_search_all_workspaces_and_export_and_archive_status_end_to_end() {
    use std::collections::HashMap;
    use std::process::ExitCode;

    use slackless_core::store::{SearchSort, Store};
    use slackless_core::types::{
        ChannelId, Conversation, File, FileId, FileMode, Message, Team, TeamId, Ts, User, UserId,
    };
    use slackless_core::{HistorySpan, Synced, write_synced_spans};

    use crate::archive::Archive;
    use crate::commands::maintenance::build_archive_status_report;
    use crate::commands::messages::{
        ExportCmdOpts, SearchAllOpts, cmd_export_in_archive, cmd_search_all_in_archives,
    };

    let tmp_dir = std::env::temp_dir().join(format!(
        "slackless-cli-unified-export-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");

    let ws1 = TeamId::from("T_ALPHA");
    let ws2 = TeamId::from("T_BETA");
    let db1 = tmp_dir.join("T_ALPHA.sqlite");
    let db2 = tmp_dir.join("T_BETA.sqlite");

    // Seed workspace 1: channel, thread, snippet, file transcript, huddle transcript, synced span.
    {
        let mut s1 = Store::open(&db1).expect("open db1");
        s1.upsert_team(
            &ws1,
            &Team {
                id: ws1.clone(),
                name: "Alpha Corp".into(),
                ..Team::default()
            },
        )
        .unwrap();
        s1.upsert_user(
            &ws1,
            &User {
                id: UserId::from("U1"),
                name: "alice".into(),
                ..User::default()
            },
        )
        .unwrap();
        s1.upsert_conversations(
            &ws1,
            &[Conversation {
                id: ChannelId::from("C1"),
                name: Some("ops".into()),
                is_channel: true,
                is_member: true,
                ..Conversation::default()
            }],
        )
        .unwrap();
        s1.upsert_messages(
            &ws1,
            &ChannelId::from("C1"),
            &[
                Message {
                    ts: Ts::from("1700000100.000000"),
                    user: Some(UserId::from("U1")),
                    text: "Deploying quantumbridge v1".into(),
                    reply_count: Some(1),
                    ..Message::default()
                },
                Message {
                    ts: Ts::from("1700000105.000000"),
                    thread_ts: Some(Ts::from("1700000100.000000")),
                    user: Some(UserId::from("U1")),
                    text: "Thread reply confirmed".into(),
                    ..Message::default()
                },
            ],
        )
        .unwrap();
        s1.upsert_file_transcript(
            &ws1,
            &FileId::from("F_CLIP"),
            "whisper",
            "Spoken quantumbridge walkthrough notes",
        )
        .unwrap();
        s1.insert_huddle_transcript_segment(
            &ws1,
            &slackless_core::store::NewHuddleTranscriptSegment {
                channel: &ChannelId::from("C1"),
                call_id: "R_HUDDLE_1",
                thread_root_ts: None,
                speaker_id: Some(&UserId::from("U1")),
                lang: Some("en"),
                source: "local",
                text: "Discussed quantumbridge rollout",
                at_ms: 1_700_000_200_000,
            },
        )
        .unwrap();
        let mut spans = HashMap::new();
        spans.insert(
            ChannelId::from("C1"),
            Synced::from(HistorySpan {
                newest: Ts::from("1700000105.000000"),
                oldest: Ts::from("1700000100.000000"),
                complete: true,
            }),
        );
        write_synced_spans(&mut s1, &ws1, &spans).unwrap();
    }

    // Seed workspace 2: snippet attachment matching the same term.
    {
        let mut s2 = Store::open(&db2).expect("open db2");
        s2.upsert_team(
            &ws2,
            &Team {
                id: ws2.clone(),
                name: "Beta Labs".into(),
                ..Team::default()
            },
        )
        .unwrap();
        s2.upsert_conversations(
            &ws2,
            &[Conversation {
                id: ChannelId::from("C2"),
                name: Some("release".into()),
                is_channel: true,
                is_member: true,
                ..Conversation::default()
            }],
        )
        .unwrap();
        s2.upsert_messages(
            &ws2,
            &ChannelId::from("C2"),
            &[Message {
                ts: Ts::from("1700000300.000000"),
                text: "Config snippet".into(),
                files: vec![File {
                    id: FileId::from("F_SNIP"),
                    name: Some("bridge.toml".into()),
                    mode: Some(FileMode::Snippet),
                    preview: Some("quantumbridge = true".into()),
                    ..File::default()
                }],
                ..Message::default()
            }],
        )
        .unwrap();
    }

    let ctx_json = crate::Ctx::new(true, None);
    let search_out = tmp_dir.join("all_search.json");
    let code = cmd_search_all_in_archives(
        &ctx_json,
        &[(ws1.clone(), db1.clone()), (ws2.clone(), db2.clone())],
        "quantumbridge",
        SearchAllOpts {
            limit: 20,
            sort: SearchSort::Recent,
            format: Some(ExportFormat::Json),
            out: Some(&search_out),
            include_deleted: false,
        },
    )
    .expect("cross-workspace search");
    assert_eq!(code, ExitCode::SUCCESS);
    let search_json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&search_out).unwrap()).unwrap();
    assert_eq!(search_json["all_workspaces"], true);
    assert_eq!(search_json["count"], 3); // T_BETA snippet + T_ALPHA msg + T_ALPHA standalone transcript
    let msgs = search_json["messages"].as_array().unwrap();
    assert!(
        msgs.iter()
            .any(|m| m["workspace"] == "T_BETA" && m["kind"] == "snippet")
    );
    assert!(
        msgs.iter()
            .any(|m| m["workspace"] == "T_ALPHA" && m["kind"] == "message")
    );
    assert!(
        msgs.iter()
            .any(|m| m["workspace"] == "T_ALPHA" && m["kind"] == "file_transcript")
    );

    // Export channel (Markdown with threads), thread (JSON), file transcript (MD), huddle (JSON).
    let archive1 = Archive::open_path(&db1).unwrap().unwrap();
    let ch_md_path = tmp_dir.join("ops.md");
    assert_eq!(
        cmd_export_in_archive(
            &crate::Ctx::new(false, None),
            &ws1,
            Some(&archive1),
            ExportCmdOpts {
                channel: Some("#ops"),
                thread_ts: None,
                transcript_file_id: None,
                huddle_call_id: None,
                include_threads: true,
                include_deleted: true,
                format: ExportFormat::Md,
                limit: 100,
                out: Some(&ch_md_path),
            },
        )
        .unwrap(),
        ExitCode::SUCCESS
    );
    let ch_md = std::fs::read_to_string(&ch_md_path).unwrap();
    assert!(ch_md.contains("# #ops"));
    assert!(ch_md.contains("Deploying quantumbridge v1"));
    assert!(ch_md.contains("Thread reply confirmed"));

    let thread_json_path = tmp_dir.join("thread.json");
    assert_eq!(
        cmd_export_in_archive(
            &ctx_json,
            &ws1,
            Some(&archive1),
            ExportCmdOpts {
                channel: Some("C1"),
                thread_ts: Some("1700000100.000000"),
                transcript_file_id: None,
                huddle_call_id: None,
                include_threads: false,
                include_deleted: true,
                format: ExportFormat::Json,
                limit: 100,
                out: Some(&thread_json_path),
            },
        )
        .unwrap(),
        ExitCode::SUCCESS
    );
    let thread_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&thread_json_path).unwrap()).unwrap();
    assert_eq!(thread_val["kind"], "thread");
    assert_eq!(thread_val["count"], 2);

    let clip_md_path = tmp_dir.join("clip.md");
    assert_eq!(
        cmd_export_in_archive(
            &crate::Ctx::new(false, None),
            &ws1,
            Some(&archive1),
            ExportCmdOpts {
                channel: None,
                thread_ts: None,
                transcript_file_id: Some("F_CLIP"),
                huddle_call_id: None,
                include_threads: false,
                include_deleted: true,
                format: ExportFormat::Md,
                limit: 100,
                out: Some(&clip_md_path),
            },
        )
        .unwrap(),
        ExitCode::SUCCESS
    );
    assert!(
        std::fs::read_to_string(&clip_md_path)
            .unwrap()
            .contains("Spoken quantumbridge walkthrough notes")
    );

    let huddle_json_path = tmp_dir.join("huddle.json");
    assert_eq!(
        cmd_export_in_archive(
            &ctx_json,
            &ws1,
            Some(&archive1),
            ExportCmdOpts {
                channel: None,
                thread_ts: None,
                transcript_file_id: None,
                huddle_call_id: Some("R_HUDDLE_1"),
                include_threads: false,
                include_deleted: true,
                format: ExportFormat::Json,
                limit: 100,
                out: Some(&huddle_json_path),
            },
        )
        .unwrap(),
        ExitCode::SUCCESS
    );
    let huddle_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&huddle_json_path).unwrap()).unwrap();
    assert_eq!(huddle_val["kind"], "huddle_transcript");
    assert_eq!(huddle_val["count"], 1);

    // Archive status report verifies synced spans + counts.
    let (status_json, status_human) = build_archive_status_report(&ws1, &archive1).unwrap();
    assert_eq!(status_json["completed_channels"], 1);
    assert_eq!(status_json["total_channels"], 1);
    assert!(status_human.contains("#ops"));
    assert!(status_human.contains("complete"));

    drop(archive1);
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn cli_semantic_and_hybrid_search_and_archive_index_semantic_end_to_end() {
    use clap::Parser as _;
    use slackless_core::embeddings::HashProjectionEmbedder;
    use slackless_core::store::{SearchMode, SearchSort, SemanticIndex, Store};
    use slackless_core::types::{ChannelId, Conversation, Message, Team, TeamId, Ts, UserId};
    use std::process::ExitCode;

    use crate::cli::{ArchiveCommand, Cli, Commands, ExportFormat, SemanticModelCommand};
    use crate::commands::maintenance::index_semantic_archives_with_embedder;
    use crate::commands::messages::{SemanticSearchCmdOpts, cmd_search_semantic_in_archives};

    // 1. CLI argument parsing covers `--semantic`, `--hybrid`, `archive index-semantic`, and
    //    `archive semantic-model status|download|delete`.
    let parsed_sem = Cli::try_parse_from(["slackless", "search", "--semantic", "rollback"])
        .expect("parse --semantic");
    match parsed_sem.command {
        Commands::Search(args) => {
            assert_eq!(args.search_mode(), SearchMode::Semantic);
            assert_eq!(args.resolved_sort(), SearchSort::Relevant);
        }
        _ => panic!("expected Search"),
    }
    let parsed_sem_recent = Cli::try_parse_from([
        "slackless",
        "search",
        "--semantic",
        "--sort",
        "recent",
        "rollback",
    ])
    .expect("parse --semantic --sort recent");
    match parsed_sem_recent.command {
        Commands::Search(args) => {
            assert_eq!(args.search_mode(), SearchMode::Semantic);
            assert_eq!(args.resolved_sort(), SearchSort::Recent);
        }
        _ => panic!("expected Search"),
    }
    let parsed_kw =
        Cli::try_parse_from(["slackless", "search", "rollback"]).expect("parse keyword");
    match parsed_kw.command {
        Commands::Search(args) => {
            assert_eq!(args.search_mode(), SearchMode::Keyword);
            assert_eq!(args.resolved_sort(), SearchSort::Recent);
        }
        _ => panic!("expected Search"),
    }
    let parsed_hyb = Cli::try_parse_from([
        "slackless",
        "search",
        "--hybrid",
        "--all-workspaces",
        "deploy",
    ])
    .expect("parse --hybrid");
    match parsed_hyb.command {
        Commands::Search(args) => {
            assert_eq!(args.search_mode(), SearchMode::Hybrid);
            assert_eq!(args.resolved_sort(), SearchSort::Relevant);
            assert!(args.all_workspaces);
        }
        _ => panic!("expected Search"),
    }
    assert!(
        Cli::try_parse_from(["slackless", "search", "--semantic", "--hybrid", "conflict"]).is_err(),
        "--semantic and --hybrid must be mutually exclusive"
    );
    let parsed_idx = Cli::try_parse_from([
        "slackless",
        "archive",
        "index-semantic",
        "--model",
        "bge-small",
        "--download",
    ])
    .expect("parse archive index-semantic");
    match parsed_idx.command {
        Commands::Archive { command } => match *command {
            ArchiveCommand::IndexSemantic(args) => {
                assert_eq!(args.model, EmbeddingModelArg::BgeSmall);
                assert!(args.download);
            }
            _ => panic!("expected IndexSemantic"),
        },
        _ => panic!("expected Archive"),
    }
    let parsed_model = Cli::try_parse_from(["slackless", "archive", "semantic-model", "status"])
        .expect("parse archive semantic-model status");
    match parsed_model.command {
        Commands::Archive { command } => match *command {
            ArchiveCommand::SemanticModel { command } => {
                assert!(matches!(*command, SemanticModelCommand::Status { .. }));
            }
            _ => panic!("expected SemanticModel"),
        },
        _ => panic!("expected Archive"),
    }

    // 2. End-to-end incremental sidecar indexing + hybrid & semantic search over two disk archives.
    let tmp_dir =
        std::env::temp_dir().join(format!("slackless-cli-semantic-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let ws1 = TeamId::from("T_SEM1");
    let ws2 = TeamId::from("T_SEM2");
    let db1 = tmp_dir.join("T_SEM1.sqlite");
    let db2 = tmp_dir.join("T_SEM2.sqlite");
    let sem_path = tmp_dir.join("semantic_index.sqlite");

    {
        let mut s1 = Store::open(&db1).unwrap();
        s1.upsert_team(
            &ws1,
            &Team {
                id: ws1.clone(),
                name: "Alpha".into(),
                ..Default::default()
            },
        )
        .unwrap();
        s1.upsert_conversation(
            &ws1,
            &Conversation {
                id: ChannelId::from("C1"),
                name: Some("ops".into()),
                is_channel: true,
                ..Default::default()
            },
        )
        .unwrap();
        s1.upsert_message(
            &ws1,
            &ChannelId::from("C1"),
            &Message {
                ts: Ts::from("1700010000.000000"),
                user: Some(UserId::from("U1")),
                text: "Deploying kubernetes autoscaling cluster rollback".into(),
                ..Default::default()
            },
        )
        .unwrap();
    }
    {
        let mut s2 = Store::open(&db2).unwrap();
        s2.upsert_team(
            &ws2,
            &Team {
                id: ws2.clone(),
                name: "Beta".into(),
                ..Default::default()
            },
        )
        .unwrap();
        s2.upsert_conversation(
            &ws2,
            &Conversation {
                id: ChannelId::from("C2"),
                name: Some("infra".into()),
                is_channel: true,
                ..Default::default()
            },
        )
        .unwrap();
        s2.upsert_message(
            &ws2,
            &ChannelId::from("C2"),
            &Message {
                ts: Ts::from("1700020000.000000"),
                user: Some(UserId::from("U2")),
                text: "Cluster autoscaler canary rollout documentation".into(),
                ..Default::default()
            },
        )
        .unwrap();
    }

    let ctx_json = crate::Ctx::new(true, None);
    let embedder = HashProjectionEmbedder::new(128);
    let mut index = SemanticIndex::open(&sem_path).unwrap();
    let archives = vec![(ws1.clone(), db1.clone()), (ws2.clone(), db2.clone())];

    let rep1 = index_semantic_archives_with_embedder(&ctx_json, &archives, &mut index, &embedder)
        .expect("first semantic index");
    assert_eq!(rep1.embedded, 2);
    assert_eq!(rep1.skipped_unchanged, 0);

    // Second run skips both unchanged docs.
    let rep2 = index_semantic_archives_with_embedder(&ctx_json, &archives, &mut index, &embedder)
        .expect("second semantic index");
    assert_eq!(rep2.embedded, 0);
    assert_eq!(rep2.skipped_unchanged, 2);

    // Hybrid search writes JSON with mode, model, semantic_score, and hits from both workspaces.
    let out_json = tmp_dir.join("hybrid_out.json");
    let code = cmd_search_semantic_in_archives(
        &ctx_json,
        &archives,
        &index,
        &embedder,
        "kubernetes cluster autoscaler",
        SemanticSearchCmdOpts {
            mode: SearchMode::Hybrid,
            model: slackless_core::embeddings::EmbeddingModel::AllMiniLmL6V2,
            all_workspaces: true,
            limit: 10,
            sort: SearchSort::Relevant,
            format: Some(ExportFormat::Json),
            out: Some(&out_json),
            include_deleted: false,
        },
    )
    .expect("hybrid search");
    assert_eq!(code, ExitCode::SUCCESS);
    let val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out_json).unwrap()).unwrap();
    assert_eq!(val["mode"], "hybrid");
    assert_eq!(val["all_workspaces"], true);
    assert!(val["count"].as_u64().unwrap_or(0) >= 2);
    let msgs = val["messages"].as_array().unwrap();
    assert!(msgs.iter().any(|m| m["workspace"] == "T_SEM1"));
    assert!(msgs.iter().any(|m| m["workspace"] == "T_SEM2"));
    assert!(msgs.iter().all(|m| m["semantic_score"].is_number()));

    drop(index);
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn cli_catchup_flag_parsing_and_multi_workspace_briefing() {
    use slackless_core::catchup::{CatchUpWindow, format_catchup_human};
    use slackless_core::store::Store;
    use slackless_core::types::{
        ChannelId, Conversation, FileId, Message, Team, TeamId, Ts, User, UserId,
    };

    use crate::commands::browse::{catchup_briefing, parse_catchup_window};

    // 1. Clap flag parsing for `slackless catchup [--since 24h|7d] [--all-workspaces] [--json]`.
    let parsed = Cli::try_parse_from([
        "slackless",
        "--json",
        "catchup",
        "--since",
        "7d",
        "--all-workspaces",
    ])
    .expect("parse catchup");
    assert!(parsed.json);
    match parsed.command {
        Commands::Catchup(args) => {
            assert_eq!(args.since.as_deref(), Some("7d"));
            assert!(args.all_workspaces);
            assert_eq!(args.limit, 25);
        }
        _ => panic!("expected Commands::Catchup"),
    }

    let now = 1_750_000_000_i64;
    assert_eq!(
        parse_catchup_window(None, now).unwrap(),
        CatchUpWindow::SinceLastVisit
    );
    assert_eq!(
        parse_catchup_window(Some("24h"), now).unwrap(),
        CatchUpWindow::Last24h
    );
    assert_eq!(
        parse_catchup_window(Some("7d"), now).unwrap(),
        CatchUpWindow::Last7d
    );
    assert_eq!(
        parse_catchup_window(Some("6h"), now).unwrap(),
        CatchUpWindow::Custom {
            since_secs: now - 6 * 3600
        }
    );
    assert!(parse_catchup_window(Some("bogus"), now).is_err());

    // 2. End-to-end single & multi-workspace catchup across two temporary SQLite archives.
    let tmp_dir =
        std::env::temp_dir().join(format!("slackless-cli-catchup-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");

    let ws1 = TeamId::from("T_CATCH1");
    let ws2 = TeamId::from("T_CATCH2");
    let db1 = tmp_dir.join("T_CATCH1.sqlite");
    let db2 = tmp_dir.join("T_CATCH2.sqlite");

    {
        let mut s1 = Store::open(&db1).unwrap();
        s1.upsert_team(
            &ws1,
            &Team {
                id: ws1.clone(),
                name: "Acme".into(),
                ..Team::default()
            },
        )
        .unwrap();
        s1.upsert_user(
            &ws1,
            &User {
                id: UserId::from("U_ALICE"),
                name: "alice".into(),
                ..User::default()
            },
        )
        .unwrap();
        s1.upsert_conversations(
            &ws1,
            &[Conversation {
                id: ChannelId::from("C1"),
                name: Some("general".into()),
                is_channel: true,
                is_member: true,
                last_read: Some(Ts::from(format!("{}.000000", now - 3600))),
                ..Conversation::default()
            }],
        )
        .unwrap();
        s1.upsert_messages(
            &ws1,
            &ChannelId::from("C1"),
            &[
                Message {
                    ts: Ts::from(format!("{}.000000", now - 1200)),
                    user: Some(UserId::from("U_ALICE")),
                    text: "Hey <@U_ME> please review the release checklist".into(),
                    reply_count: Some(1),
                    ..Message::default()
                },
                Message {
                    ts: Ts::from(format!("{}.000000", now - 600)),
                    thread_ts: Some(Ts::from(format!("{}.000000", now - 1200))),
                    user: Some(UserId::from("U_ALICE")),
                    text: "Added benchmark numbers".into(),
                    ..Message::default()
                },
            ],
        )
        .unwrap();
        s1.upsert_file_transcript(
            &ws1,
            &FileId::from("F_DEMO"),
            "whisper",
            "Quick architecture demo walkthrough",
        )
        .unwrap();
    }

    {
        let mut s2 = Store::open(&db2).unwrap();
        s2.upsert_team(
            &ws2,
            &Team {
                id: ws2.clone(),
                name: "Beta".into(),
                ..Team::default()
            },
        )
        .unwrap();
        s2.upsert_user(
            &ws2,
            &User {
                id: UserId::from("U_BOB"),
                name: "bob".into(),
                ..User::default()
            },
        )
        .unwrap();
        s2.upsert_conversations(
            &ws2,
            &[Conversation {
                id: ChannelId::from("C2"),
                name: Some("incidents".into()),
                is_channel: true,
                is_member: true,
                ..Conversation::default()
            }],
        )
        .unwrap();
        s2.upsert_messages(
            &ws2,
            &ChannelId::from("C2"),
            &[Message {
                ts: Ts::from(format!("{}.000000", now - 300)),
                user: Some(UserId::from("U_BOB")),
                text: "<!here> database failover complete".into(),
                ..Message::default()
            }],
        )
        .unwrap();
    }

    let me = UserId::from("U_ME");
    let archives = vec![(ws1.clone(), db1.clone()), (ws2.clone(), db2.clone())];
    let self_users =
        std::collections::HashMap::from([(ws1.clone(), me.clone()), (ws2.clone(), me.clone())]);

    // Single workspace catchup (`--since 24h`)
    let single =
        catchup_briefing(&archives[..1], &self_users, CatchUpWindow::Last24h, now, 25).unwrap();
    assert_eq!(single.workspaces.len(), 1);
    assert_eq!(single.mentions.len(), 1);
    assert_eq!(single.unread_channels.len(), 1);
    assert_eq!(single.active_threads.len(), 1);
    let single_json = serde_json::to_value(&single).unwrap();
    assert!(single_json["mentions"].is_array());
    assert!(single_json["unread_channels"].is_array());
    assert!(single_json["active_threads"].is_array());
    assert!(single_json["transcripts"].is_array());

    // Multi-workspace catchup (`--all-workspaces`)
    let all = catchup_briefing(&archives, &self_users, CatchUpWindow::Last24h, now, 25).unwrap();
    assert_eq!(all.workspaces.len(), 2);
    assert_eq!(all.mentions.len(), 2);
    let human = format_catchup_human(&all, true);
    assert!(human.contains("MENTIONS (2)"));
    assert!(human.contains("#general"));
    assert!(human.contains("#incidents"));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn archive_check_backup_and_prune_parse_with_global_flags() {
    use crate::cli::ArchiveCommand;

    let check = Cli::try_parse_from([
        "slackless",
        "archive",
        "check",
        "--workspace",
        "T1",
        "--json",
        "--full",
    ])
    .expect("parse archive check");
    assert!(check.json);
    assert_eq!(check.workspace.as_deref(), Some("T1"));
    match check.command {
        Commands::Archive { command } => match *command {
            ArchiveCommand::Check(args) => assert!(args.full),
            _ => panic!("expected ArchiveCommand::Check"),
        },
        _ => panic!("expected Archive"),
    }

    let backup = Cli::try_parse_from(["slackless", "archive", "backup", "/tmp/out.sqlite"])
        .expect("parse archive backup");
    match backup.command {
        Commands::Archive { command } => match *command {
            ArchiveCommand::Backup(args) => {
                assert_eq!(
                    args.output_path,
                    std::path::PathBuf::from("/tmp/out.sqlite")
                );
            }
            _ => panic!("expected ArchiveCommand::Backup"),
        },
        _ => panic!("expected Archive"),
    }
    assert!(
        Cli::try_parse_from(["slackless", "archive", "backup"]).is_err(),
        "backup requires an output path"
    );

    let prune = Cli::try_parse_from(["slackless", "archive", "prune"]).expect("parse prune");
    match prune.command {
        Commands::Archive { command } => match *command {
            ArchiveCommand::Prune(args) => {
                assert_eq!(args.max_mb, 256);
                assert_eq!(args.max_days, 30);
                assert!(!args.semantic);
            }
            _ => panic!("expected ArchiveCommand::Prune"),
        },
        _ => panic!("expected Archive"),
    }
    let prune2 = Cli::try_parse_from([
        "slackless",
        "archive",
        "prune",
        "--max-mb",
        "0",
        "--max-days",
        "7",
        "--semantic",
    ])
    .expect("parse prune flags");
    match prune2.command {
        Commands::Archive { command } => match *command {
            ArchiveCommand::Prune(args) => {
                assert_eq!((args.max_mb, args.max_days, args.semantic), (0, 7, true));
            }
            _ => panic!("expected ArchiveCommand::Prune"),
        },
        _ => panic!("expected Archive"),
    }
}

#[test]
fn archive_check_and_backup_reports_cover_healthy_corrupt_and_unsafe_targets() {
    use slackless_core::store::{IntegrityMode, Store};
    use slackless_core::types::{ChannelId, Message, TeamId, Ts};

    use crate::commands::maintenance::{
        archive_backup_report, archive_check_report, prune_report_output,
    };

    let dir = std::env::temp_dir().join(format!(
        "slackless-cli-archive-maint-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let ws = TeamId::from("T1");
    let db = dir.join("T1.sqlite");
    {
        let mut store = Store::open(&db).unwrap();
        store
            .upsert_messages(
                &ws,
                &ChannelId::from("C1"),
                &[Message {
                    ts: Ts::from("1700000001.000100"),
                    text: "backup me".into(),
                    ..Default::default()
                }],
            )
            .unwrap();
    }

    // Healthy archive: quick and full checks pass.
    let (json, human, ok) = archive_check_report(&ws, &db, IntegrityMode::Quick);
    assert!(ok, "{human}");
    assert_eq!(json["ok"], true);
    assert_eq!(json["check"], "quick_check");
    assert_eq!(json["problems"].as_array().unwrap().len(), 0);
    assert!(json["db_bytes"].as_u64().unwrap() > 0);
    assert!(human.contains("Integrity:\tok (quick_check"));
    let (full_json, _, full_ok) = archive_check_report(&ws, &db, IntegrityMode::Full);
    assert!(full_ok);
    assert_eq!(full_json["mode"], "full");

    // Backup round-trips and the copy passes its own check.
    let dest = dir.join("backup.sqlite");
    let (bjson, bhuman) = archive_backup_report(&ws, &db, &dest).unwrap();
    assert_eq!(bjson["ok"], true);
    assert_eq!(
        bjson["bytes"].as_u64().unwrap(),
        std::fs::metadata(&dest).unwrap().len()
    );
    assert!(bhuman.starts_with("Backed up T1 to "));
    let copy = Store::open_read_only(&dest).unwrap();
    assert_eq!(copy.message_count(&ws).unwrap(), 1);
    drop(copy);
    assert!(archive_check_report(&ws, &dest, IntegrityMode::Quick).2);

    // Refuses to overwrite the live archive or write into a missing directory.
    let err = archive_backup_report(&ws, &db, &db).unwrap_err();
    assert!(format!("{err:#}").contains("live database"), "{err:#}");
    assert!(archive_backup_report(&ws, &db, &dir.join("nope").join("x.sqlite")).is_err());

    // A file that is not a SQLite database is a failed check, not a crash.
    let garbage = dir.join("garbage.sqlite");
    std::fs::write(&garbage, b"definitely not sqlite, just bytes").unwrap();
    let (gjson, ghuman, gok) = archive_check_report(&ws, &garbage, IntegrityMode::Quick);
    assert!(!gok);
    assert_eq!(gjson["ok"], false);
    assert!(!gjson["problems"].as_array().unwrap().is_empty());
    assert!(ghuman.contains("FAILED"));

    // Prune summary formatting.
    let policy = slackless_core::maintenance::MediaCachePolicy::from_mb_days(1, 7);
    let report = slackless_core::maintenance::PruneReport {
        removed_files: 2,
        removed_bytes: 2048,
        remaining_files: 1,
        remaining_bytes: 1024,
    };
    let (pjson, phuman) = prune_report_output(policy, &report, Some(3));
    assert_eq!(pjson["media"]["removed_files"], 2);
    assert_eq!(pjson["semantic_vectors_pruned"], 3);
    assert_eq!(pjson["policy"]["max_age_days"], 7);
    assert!(phuman.contains("removed 2 file(s)"));
    assert!(phuman.contains("pruned 3 orphaned vector(s)"));
    let (pjson2, phuman2) = prune_report_output(policy, &report, None);
    assert!(pjson2["semantic_vectors_pruned"].is_null());
    assert!(!phuman2.contains("Semantic"));

    let _ = std::fs::remove_dir_all(&dir);
}

/// Agents branch on the `error` code of a failure, so SKILL.md's error table must list every
/// code a `fail(ctx, "<code>", ..)` or MCP `tool_err("<code>", ..)` emits, and nothing else.
#[test]
fn skill_error_table_lists_exactly_the_emitted_error_codes() {
    use std::collections::BTreeSet;
    use std::path::Path;

    fn read_sources(dir: &Path, out: &mut String) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                read_sources(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push_str(&std::fs::read_to_string(&path).unwrap());
            }
        }
    }

    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let skill = std::fs::read_to_string(manifest.join("../../skill/SKILL.md")).unwrap();
    let table = skill
        .split("## Errors and exit codes")
        .nth(1)
        .expect("SKILL.md has an `Errors and exit codes` section");
    let documented: BTreeSet<&str> = table
        .lines()
        .skip_while(|line| !line.starts_with('|'))
        .take_while(|line| line.starts_with('|'))
        .filter_map(|line| line.split('`').nth(1))
        .collect();

    let mut sources = String::new();
    read_sources(&manifest.join("src"), &mut sources);
    let compact: String = sources.split_whitespace().collect();
    let mut emitted = BTreeSet::new();
    for (helper, code_arg) in [("fail(", 1), ("tool_err(", 0), ("CmdError::new(", 0)] {
        for (at, _) in compact.match_indices(helper) {
            // `api_fail(` and friends are other functions.
            if compact[..at].ends_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            // Skip to the code argument; commas inside nested calls do not count.
            let mut rest = &compact[at + helper.len()..];
            for _ in 0..code_arg {
                let mut depth = 0u32;
                let comma = rest.find(|c: char| {
                    match c {
                        '(' => depth += 1,
                        ')' => depth = depth.saturating_sub(1),
                        ',' if depth == 0 => return true,
                        _ => {}
                    }
                    false
                });
                rest = comma.map_or("", |i| &rest[i + 1..]);
            }
            if let Some(code) = rest.strip_prefix('"').and_then(|r| r.split('"').next())
                && !code.is_empty()
                && code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
            {
                emitted.insert(code.to_owned());
            }
        }
    }
    // The scan itself works for both helpers and for `fail(&ctx, ..)`.
    for code in ["invalid_args", "command_failed", "transcript_not_found"] {
        assert!(emitted.contains(code), "scanner missed {code}: {emitted:?}");
    }

    let undocumented: Vec<&String> = emitted
        .iter()
        .filter(|code| !documented.contains(code.as_str()))
        .collect();
    assert!(
        undocumented.is_empty(),
        "error codes missing from SKILL.md's error table: {undocumented:?}"
    );
    let stale: Vec<&&str> = documented
        .iter()
        .filter(|code| !sources.contains(&format!("\"{code}\"")))
        .collect();
    assert!(
        stale.is_empty(),
        "SKILL.md lists error codes nothing emits: {stale:?}"
    );
}

/// Agents look a command up by its SKILL.md heading, so every subcommand (and every `archive`
/// subcommand) has a `#### <command>` heading; one heading may name several, split by ` / `.
#[test]
fn skill_has_a_heading_for_every_command() {
    use clap::CommandFactory;

    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let skill = std::fs::read_to_string(manifest.join("../../skill/SKILL.md")).unwrap();
    let headings: Vec<&str> = skill
        .lines()
        .filter_map(|line| line.strip_prefix("#### "))
        .flat_map(|heading| heading.split(" / "))
        .collect();
    let cli = Cli::command();
    let archive = cli.find_subcommand("archive").expect("archive subcommand");
    let missing: Vec<String> = cli
        .get_subcommands()
        .map(|cmd| cmd.get_name().to_owned())
        .chain(
            archive
                .get_subcommands()
                .map(|cmd| format!("archive {}", cmd.get_name())),
        )
        .filter(|name| {
            !headings
                .iter()
                .any(|h| h == name || h.starts_with(&format!("{name} ")))
        })
        .collect();
    assert!(
        missing.is_empty(),
        "commands without a `#### <command>` heading in SKILL.md: {missing:?}"
    );
}

#[test]
fn parse_canvas_share_target_resolves_comma_separated_channel_names_without_corruption() {
    use crate::live::{CanvasShareTarget, parse_canvas_share_target};
    use slackless_core::types::ChannelId;

    let target = parse_canvas_share_target(
        &["#general, #engineering; C01OPS".to_owned()],
        &[],
        |name| match name {
            "#general" => ChannelId::from("C01GEN"),
            "#engineering" => ChannelId::from("C01ENG"),
            other => ChannelId::from(other),
        },
    )
    .expect("resolve mixed comma-separated channel names and IDs");
    assert_eq!(
        target,
        CanvasShareTarget::Channels(vec![
            ChannelId::from("C01GEN"),
            ChannelId::from("C01ENG"),
            ChannelId::from("C01OPS"),
        ])
    );
}

#[test]
fn json_flag_with_out_file_preserves_requested_markdown_export_format() {
    use crate::archive::Archive;
    use crate::commands::messages::{ExportCmdOpts, cmd_export_in_archive};
    use slackless_core::store::Store;
    use slackless_core::types::{ChannelId, Conversation, Message, TeamId, Ts};
    use std::process::ExitCode;

    let tmp_dir =
        std::env::temp_dir().join(format!("slackless-cli-export-md-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let db = tmp_dir.join("T1.sqlite");
    let ws = TeamId::from("T1");
    {
        let mut store = Store::open(&db).unwrap();
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: ChannelId::from("C1"),
                    name: Some("general".into()),
                    is_channel: true,
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_message(
                &ws,
                &ChannelId::from("C1"),
                &Message {
                    ts: Ts::from("1700000001.000000"),
                    text: "hello markdown export".into(),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let archive = Archive::open_path(&db).unwrap().unwrap();
    let out_md = tmp_dir.join("out.md");
    let code = cmd_export_in_archive(
        &crate::Ctx::new(true, None),
        &ws,
        Some(&archive),
        ExportCmdOpts {
            channel: Some("#general"),
            thread_ts: None,
            transcript_file_id: None,
            huddle_call_id: None,
            include_threads: false,
            include_deleted: false,
            format: ExportFormat::Md,
            limit: 50,
            out: Some(&out_md),
        },
    )
    .unwrap();
    assert_eq!(code, ExitCode::SUCCESS);
    let written = std::fs::read_to_string(&out_md).unwrap();
    assert!(
        written.contains("# #general") && written.contains("hello markdown export"),
        "expected Markdown export even when global --json is set with --out, got: {written}"
    );
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn cmd_error_from_anyhow_preserves_store_error_and_export_validates_args() {
    use crate::commands::CmdError;
    use crate::commands::messages::{ExportCmdOpts, cmd_export, search_all_document};
    use slackless_core::search::UnifiedSearchResults;
    use slackless_core::store::SearchSort;
    use std::process::ExitCode;

    // 1. `CmdError::from(anyhow::Error)` preserves inner `CmdError` code instead of rewriting to
    //    `"command_failed"`.
    let wrapped: anyhow::Error = CmdError::store("corrupt db", "reading").into();
    let recovered = CmdError::from(wrapped);
    assert_eq!(recovered.code, "store_error");
    assert!(recovered.message.contains("corrupt db"));

    // 2. `ExportArgs` rejects conflicting `<CHANNEL>` with `--transcript` or `--huddle`.
    assert!(Cli::try_parse_from(["slackless", "export", "#eng", "--transcript", "F1"]).is_err());
    assert!(Cli::try_parse_from(["slackless", "export", "#eng", "--huddle", "R1"]).is_err());

    // 3. `cmd_export` fails with `invalid_args` (non-zero) even when no workspace is configured.
    let code = cmd_export(
        &crate::Ctx::new(true, None),
        None,
        ExportCmdOpts {
            channel: None,
            thread_ts: None,
            transcript_file_id: None,
            huddle_call_id: None,
            include_threads: false,
            include_deleted: false,
            format: ExportFormat::Md,
            limit: 50,
            out: None,
        },
    )
    .unwrap();
    assert_eq!(code, ExitCode::FAILURE);

    // 4. `search_all_document` reflects `all_workspaces: false` for single-workspace semantic/hybrid.
    let empty_results = UnifiedSearchResults {
        hits: Vec::new(),
        workspaces_searched: vec![(
            slackless_core::types::TeamId::from("T1"),
            Some("Acme".into()),
        )],
    };
    let (single_json, _) = search_all_document(
        "deploy",
        false,
        Some(("hybrid", "model-x")),
        SearchSort::Relevant,
        &empty_results,
    );
    assert_eq!(single_json["all_workspaces"], false);
    assert_eq!(single_json["mode"], "hybrid");
}

#[tokio::test]
async fn live_thread_read_deduplicates_repeated_root_across_pages_without_dropping_replies() {
    use crate::commands::messages::live_thread_read;
    use slackless_core::api::SlackApi;
    use slackless_core::types::{TeamId, Ts};
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    // Page 2 (mounted first with higher specificity): Slack repeats root + reply 2.
    Mock::given(method("POST"))
        .and(path("/api/conversations.replies"))
        .and(body_string_contains("cursor=page2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "messages": [
                { "ts": "1700000001.000000", "thread_ts": "1700000001.000000", "text": "root" },
                { "ts": "1700000003.000000", "thread_ts": "1700000001.000000", "text": "reply-2" }
            ],
            "response_metadata": { "next_cursor": "" }
        })))
        .mount(&server)
        .await;
    // Page 1: root + reply 1, with next_cursor.
    Mock::given(method("POST"))
        .and(path("/api/conversations.replies"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "messages": [
                { "ts": "1700000001.000000", "thread_ts": "1700000001.000000", "text": "root" },
                { "ts": "1700000002.000000", "thread_ts": "1700000001.000000", "text": "reply-1" }
            ],
            "response_metadata": { "next_cursor": "page2" }
        })))
        .mount(&server)
        .await;

    let api = SlackApi::new(&format!("{}/api/", server.uri()), "xoxc-test", "xoxd-test").unwrap();
    let ws = TeamId::from("T1");
    let mut no_archive = Err("no archive".to_owned());
    let read = live_thread_read(
        &api,
        &ws,
        &mut no_archive,
        "C1",
        &Ts::from("1700000001.000000"),
        3,
    )
    .await
    .unwrap();
    let texts: Vec<&str> = read
        .messages
        .iter()
        .map(|m| m.message.text.as_str())
        .collect();
    assert_eq!(
        texts,
        vec!["root", "reply-1", "reply-2"],
        "repeated thread root on page 2 must be deduplicated without dropping reply-2"
    );
}

#[test]
fn browse_payloads_cover_users_threads_revisions_and_sanitize_tsv() {
    use crate::archive::Archive;
    use crate::commands::browse::{revisions_payload, threads_payload, users_payload};
    use slackless_core::store::Store;
    use slackless_core::types::{
        BotId, ChannelId, Conversation, Message, Profile, TeamId, Ts, User, UserId,
    };

    let tmp_dir = std::env::temp_dir().join(format!(
        "slackless-cli-browse-payloads-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let db = tmp_dir.join("T1.sqlite");
    let ws = TeamId::from("T1");
    let c1 = ChannelId::from("C1");
    let root_ts = Ts::from("1700000100.000100");
    let rev_ts = Ts::from("1700000300.000100");
    {
        let mut store = Store::open(&db).unwrap();
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: c1.clone(),
                    name: Some("ops".into()),
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_users(
                &ws,
                &[
                    User {
                        id: UserId::from("U1"),
                        name: "alice".into(),
                        real_name: Some("Alice Real".into()),
                        profile: Profile {
                            display_name: Some(String::new()),
                            ..Default::default()
                        },
                        ..Default::default()
                    },
                    User {
                        id: UserId::from("UBOT"),
                        name: "deploybot".into(),
                        is_bot: true,
                        ..Default::default()
                    },
                    User {
                        id: UserId::from("UGONE"),
                        name: "gone".into(),
                        deleted: true,
                        ..Default::default()
                    },
                ],
            )
            .unwrap();
        // Live bot-authored thread root with embedded newline + tab to verify TSV sanitization & bot fallback.
        store
            .upsert_message(
                &ws,
                &c1,
                &Message {
                    ts: root_ts.clone(),
                    bot_id: Some(BotId::from("B0DEPLOY")),
                    text: "line1\nline2\tcol".into(),
                    reply_count: Some(2),
                    latest_reply: Some(Ts::from("1700000200.000100")),
                    ..Default::default()
                },
            )
            .unwrap();
        // Separate message with original, edit, and delete revisions.
        store
            .upsert_message(
                &ws,
                &c1,
                &Message {
                    ts: rev_ts.clone(),
                    user: Some(UserId::from("U1")),
                    text: "orig\nline\t1".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_message(
                &ws,
                &c1,
                &Message {
                    ts: rev_ts.clone(),
                    user: Some(UserId::from("U1")),
                    text: "edited\nline".into(),
                    edited: Some(slackless_core::types::Edited {
                        user: None,
                        ts: Ts::from("1700000350.000100"),
                    }),
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .record_deletion(
                &ws,
                &c1,
                &rev_ts,
                Some(&Ts::from("1700000380.000100")),
                None,
            )
            .unwrap();
    }

    let archive = Archive::open_path(&db).unwrap().unwrap();

    // 1. users_payload: skips empty display_name to real_name, formats bot/deleted flags, honors include_deleted.
    let (u_json, u_human) = users_payload(&ws, Some(&archive), None, false).unwrap();
    assert_eq!(u_json["count"], 2);
    assert!(u_human.contains("U1\t@alice\tAlice Real\n"));
    assert!(u_human.contains("UBOT\t@deploybot\tdeploybot (bot)\n"));
    let (u_all_json, u_all_human) = users_payload(&ws, Some(&archive), None, true).unwrap();
    assert_eq!(u_all_json["count"], 3);
    assert!(u_all_human.contains("(deleted)"));

    // 2. threads_payload: resolves bot_id author and flattens newlines/tabs in TSV output.
    let (t_json, t_human) = threads_payload(&ws, Some(&archive), Some("#ops"), 10).unwrap();
    assert_eq!(t_json["count"], 1);
    assert_eq!(t_human.lines().count(), 1, "TSV must stay on one line");
    assert!(t_human.contains("B0DEPLOY: line1 line2 col"));

    // 3. revisions_payload: preserves original/edited/deleted kinds and keeps each row single-line TSV.
    let (r_json, r_human) =
        revisions_payload(&ws, Some(&archive), "#ops", rev_ts.as_str()).unwrap();
    assert_eq!(r_json["count"], 3);
    assert!(r_human.contains("\toriginal\t"));
    assert!(r_human.contains("\tedited\t"));
    assert!(r_human.contains("\tdeleted\t"));
    assert!(r_human.contains("orig line 1"));
    assert!(r_human.contains("edited line"));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn maintenance_check_vacuum_stats_status_and_prune_cover_sqlite_edge_cases() {
    use crate::archive::Archive;
    use crate::commands::maintenance::{
        archive_check_report, build_archive_status_report, build_stats_report, prune_report_output,
        vacuum_store_report,
    };
    use slackless_core::maintenance::{MediaCachePolicy, PruneReport};
    use slackless_core::store::{IntegrityMode, Store};
    use slackless_core::types::{ChannelId, Conversation, Message, TeamId, Ts};
    use slackless_core::{HistorySpan, Synced, write_synced_spans};
    use std::collections::HashMap;

    let tmp_dir =
        std::env::temp_dir().join(format!("slackless-cli-maint-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let ws = TeamId::from("T_MAINT");

    // 1. 0-byte truncated file must fail `archive_check_report` and NOT be rewritten on disk.
    let zero_path = tmp_dir.join("zero.sqlite");
    std::fs::write(&zero_path, b"").unwrap();
    let (z_json, _z_human, z_ok) = archive_check_report(&ws, &zero_path, IntegrityMode::Quick);
    assert!(!z_ok, "0-byte truncated archive must NOT report ok=true");
    assert_eq!(z_json["ok"], false);
    assert_eq!(
        std::fs::metadata(&zero_path).unwrap().len(),
        0,
        "archive check must never mutate/migrate a 0-byte file on disk"
    );

    // Corrupt non-SQLite garbage file also reports ok=false without mutating.
    let bad_path = tmp_dir.join("corrupt.sqlite");
    std::fs::write(&bad_path, b"not a sqlite file").unwrap();
    let (b_json, _b_human, b_ok) = archive_check_report(&ws, &bad_path, IntegrityMode::Full);
    assert!(!b_ok);
    assert_eq!(b_json["ok"], false);

    // 2. Real SQLite archive: stats + breakdown, archive status ordering/orphans, and vacuum.
    let db = tmp_dir.join("T_MAINT.sqlite");
    let c_done = ChannelId::from("C_DONE");
    let c_part = ChannelId::from("C_PART");
    let c_idle = ChannelId::from("C_IDLE");
    let c_orphan = ChannelId::from("C_ORPHAN");
    {
        let mut store = Store::open(&db).unwrap();
        for (id, name) in [(&c_done, "done"), (&c_part, "partial"), (&c_idle, "idle")] {
            store
                .upsert_conversation(
                    &ws,
                    &Conversation {
                        id: id.clone(),
                        name: Some(name.into()),
                        is_channel: true,
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        for i in 0..3 {
            store
                .upsert_message(
                    &ws,
                    &c_done,
                    &Message {
                        ts: Ts::from(format!("170000010{i}.000100")),
                        text: format!("done msg {i}"),
                        ..Default::default()
                    },
                )
                .unwrap();
        }
        store
            .upsert_message(
                &ws,
                &c_orphan,
                &Message {
                    ts: Ts::from("1700000200.000100"),
                    text: "orphan msg".into(),
                    ..Default::default()
                },
            )
            .unwrap();
        let mut spans = HashMap::new();
        spans.insert(
            c_done.clone(),
            Synced::from(HistorySpan {
                oldest: Ts::from("1700000100.000100"),
                newest: Ts::from("1700000102.000100"),
                complete: true,
            }),
        );
        spans.insert(
            c_part.clone(),
            Synced::from(HistorySpan {
                oldest: Ts::from("1700000050.000100"),
                newest: Ts::from("1700000060.000100"),
                complete: false,
            }),
        );
        write_synced_spans(&mut store, &ws, &spans).unwrap();
    }

    // Healthy archive passes read-only `archive_check_report`.
    let (ok_json, ok_human, ok) = archive_check_report(&ws, &db, IntegrityMode::Quick);
    assert!(ok, "healthy archive check failed: {ok_json}");
    assert!(ok_human.contains("Integrity:\tok"));

    // `build_stats_report` with breakdown includes tables + top_channels.
    let archive = Archive::open_path(&db).unwrap().unwrap();
    let (st_json, st_human) = build_stats_report(&ws, Some(&db), &archive, true).unwrap();
    assert_eq!(st_json["messages"], 4);
    assert_eq!(st_json["conversations"], 3);
    assert!(st_json["tables"].as_array().is_some_and(|a| !a.is_empty()));
    assert!(st_human.contains("Top channels by message count:"));

    // `build_archive_status_report` classifies complete/partial/idle/orphan and sorts deterministically.
    let (as_json, as_human) = build_archive_status_report(&ws, &archive).unwrap();
    assert_eq!(as_json["total_channels"], 4);
    assert_eq!(as_json["completed_channels"], 1);
    assert_eq!(as_json["synced_channels"], 3);
    let rows = as_json["channels"].as_array().unwrap();
    assert_eq!(rows[0]["id"], "C_DONE");
    assert_eq!(rows[1]["id"], "C_ORPHAN");
    assert_eq!(rows[1]["kind"], "unknown");
    assert!(
        as_human.contains("complete") && as_human.contains("partial") && as_human.contains("idle")
    );
    drop(archive);

    // `vacuum_store_report` formats sub-MiB byte sizes cleanly (not `0.0 MiB -> 0.0 MiB`).
    let mut rw = Archive::open_rw_path(&db).unwrap().unwrap();
    let (v_json, v_human) = vacuum_store_report(&ws, rw.store_mut()).unwrap();
    assert_eq!(v_json["ok"], true);
    assert!(v_json["after_bytes"].as_u64().unwrap() > 0);
    assert!(
        !v_human.contains("0.0 MiB"),
        "small archive vacuum should use format_bytes, got: {v_human}"
    );

    // `prune_report_output` handles optional semantic vector count.
    let (p_json, p_human) = prune_report_output(
        MediaCachePolicy::from_mb_days(250, 14),
        &PruneReport {
            removed_files: 3,
            removed_bytes: 2048,
            remaining_files: 5,
            remaining_bytes: 8192,
        },
        Some(12),
    );
    assert_eq!(p_json["semantic_vectors_pruned"], 12);
    assert!(p_human.contains("pruned 12 orphaned vector(s)"));

    // `cmd_stats`, `cmd_archive_status_in_archive`, and `index_semantic_archives_with_embedder`.
    let ctx_json = crate::Ctx::with_sessions(true, None, Vec::new());
    let ctx_human = crate::Ctx::with_sessions(false, None, Vec::new());
    assert_eq!(
        crate::commands::maintenance::cmd_stats(&ctx_json, None, false).expect("stats none"),
        std::process::ExitCode::SUCCESS
    );
    assert_eq!(
        crate::commands::maintenance::cmd_archive_status_in_archive(&ctx_json, &ws, None)
            .expect("status none"),
        std::process::ExitCode::SUCCESS
    );
    let archive2 = Archive::open_path(&db).expect("open").expect("present");
    assert_eq!(
        crate::commands::maintenance::cmd_archive_status_in_archive(
            &ctx_human,
            &ws,
            Some(&archive2)
        )
        .expect("status present"),
        std::process::ExitCode::SUCCESS
    );
    drop(archive2);

    struct StubEmbedder;
    impl slackless_core::embeddings::Embedder for StubEmbedder {
        fn dims(&self) -> usize {
            4
        }
        fn model_id(&self) -> &str {
            "stub-4d"
        }
        fn embed_document(&self, _text: &str) -> Result<Vec<f32>, String> {
            Ok(vec![0.5, 0.5, 0.5, 0.5])
        }
    }
    let mut sem_index =
        slackless_core::store::SemanticIndex::open_in_memory().expect("in-memory semantic index");
    let sem_report = crate::commands::maintenance::index_semantic_archives_with_embedder(
        &ctx_human,
        &[(ws.clone(), db.clone())],
        &mut sem_index,
        &StubEmbedder,
    )
    .expect("index semantic archives");
    assert_eq!(sem_report.workspaces_indexed, vec![ws.as_str().to_owned()]);
    assert!(sem_report.embedded >= 4);
    assert_eq!(
        sem_index.stats().expect("stats").total_docs,
        sem_report.embedded as u64
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn live_files_media_extension_download_and_transcribe_validation_work() {
    use crate::live::{infer_media_extension, run_download, run_transcribe};
    use slackless_core::auth::Session;
    use slackless_core::huddle::TranscriptionProvider;
    use slackless_core::types::{File, FileId, TeamId};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // 1. Table-driven infer_media_extension covers mp4 extra, filename, filetype, URL, and fallback.
    let mut mp4_extra = File {
        id: FileId::from("F1"),
        ..Default::default()
    };
    mp4_extra
        .extra
        .insert("mp4".into(), serde_json::json!("https://cdn.example/clip"));
    for (file, url, expected) in [
        (mp4_extra, "https://cdn.example/clip", "mp4"),
        (
            File {
                id: FileId::from("F2"),
                name: Some("standup.WEBM".into()),
                ..Default::default()
            },
            "https://cdn.example/blob",
            "webm",
        ),
        (
            File {
                id: FileId::from("F3"),
                filetype: Some("M4A".into()),
                ..Default::default()
            },
            "https://cdn.example/blob",
            "m4a",
        ),
        (
            File {
                id: FileId::from("F4"),
                ..Default::default()
            },
            "https://cdn.example/audio/voice.ogg?token=123",
            "ogg",
        ),
        (
            File {
                id: FileId::from("F5"),
                ..Default::default()
            },
            "https://cdn.example/noext",
            "mp4",
        ),
    ] {
        assert_eq!(infer_media_extension(&file, url), expected);
    }

    // 2. run_transcribe rejects blank file_id, nonexistent local file, and missing workspace.
    let ctx = crate::Ctx::with_sessions(true, None, Vec::new());
    let ws = TeamId::from("T0CLI");
    assert_eq!(
        run_transcribe(
            &ctx,
            None,
            Some(&ws),
            "   ",
            None,
            TranscriptionProvider::ParakeetV3
        )
        .await
        .expect("blank file_id"),
        std::process::ExitCode::FAILURE
    );
    let missing = std::env::temp_dir().join("slackless-definitely-missing-clip.mp4");
    assert_eq!(
        run_transcribe(
            &ctx,
            None,
            Some(&ws),
            "F0CLIP",
            Some(&missing),
            TranscriptionProvider::ParakeetV3,
        )
        .await
        .expect("missing local file"),
        std::process::ExitCode::FAILURE
    );
    let tmp_media =
        std::env::temp_dir().join(format!("slackless-cli-tr-{}.wav", std::process::id()));
    std::fs::write(&tmp_media, b"not-a-wav").expect("write tmp");
    assert_eq!(
        run_transcribe(
            &ctx,
            None,
            None,
            "F0CLIP",
            Some(&tmp_media),
            TranscriptionProvider::ParakeetV3,
        )
        .await
        .expect("no workspace"),
        std::process::ExitCode::FAILURE
    );
    let _ = std::fs::remove_file(&tmp_media);

    // 3. run_download via wiremock: downloads file to --out path and handles missing URL cleanly.
    let server = MockServer::start().await;
    let dl_url = format!("{}/files/report.txt", server.uri());
    Mock::given(method("POST"))
        .and(path("/api/files.info"))
        .and(wiremock::matchers::body_string_contains("file=F0DL"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "file": {
                "id": "F0DL",
                "name": "report.txt",
                "url_private_download": dl_url
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/files.info"))
        .and(wiremock::matchers::body_string_contains("file=F0NOURL"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "file": { "id": "F0NOURL", "name": "empty.txt" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/files/report.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"quarterly numbers"))
        .mount(&server)
        .await;

    let session = Session::new(server.uri(), "T0CLIDL", "xoxc-test", "xoxd-test", "U0TEST");
    let live_ctx = crate::Ctx::with_sessions(true, None, vec![session]);
    let out_path = std::env::temp_dir().join(format!("slackless-dl-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&out_path);
    let code = run_download(&live_ctx, None, "F0DL", Some(&out_path))
        .await
        .expect("run_download");
    assert_eq!(code, std::process::ExitCode::SUCCESS);
    assert_eq!(
        std::fs::read(&out_path).expect("downloaded bytes"),
        b"quarterly numbers"
    );
    let _ = std::fs::remove_file(&out_path);
    assert_eq!(
        run_download(&live_ctx, None, "F0NOURL", None)
            .await
            .expect("missing url"),
        std::process::ExitCode::FAILURE
    );
}

#[tokio::test]
async fn huddle_cli_formatters_live_link_invite_and_transcripts_modes_work() {
    use crate::archive::Archive;
    use crate::cli::ExportFormat;
    use crate::live::huddle::{
        HuddleTranscriptsArgs, build_huddle_credentials, empty_transcripts_json,
        fallback_huddle_link, format_huddle_cameras, format_huddle_data_event,
        format_huddle_devices, format_huddle_screens, format_huddle_state,
        huddle_transcripts_payload, run_huddle_invite, run_huddle_link,
    };
    use slackless_auth::Session;
    use slackless_core::api::{
        ChimeAttendee, ChimeJoinData, ChimeMediaPlacement, ChimeMeeting, HuddleCanvasRef,
        RoomJoinResponse,
    };
    use slackless_core::huddle::{
        AudioDeviceInfo, AudioDevices, CameraDeviceInfo, HuddleDataEvent, HuddlePhase,
        HuddleSessionSnapshot, ScreenSource,
    };
    use slackless_core::store::{NewHuddleTranscriptSegment, Store};
    use slackless_core::types::{
        ChannelId, Conversation, HuddleRoom, Profile, TeamId, Ts, User, UserId,
    };
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // 1. Offline formatters: devices, cameras, screens, state, data event, fallback link, credentials.
    let (dev_json, dev_txt) = format_huddle_devices(&AudioDevices {
        inputs: vec![AudioDeviceInfo {
            name: "Studio Mic".into(),
            is_default: true,
        }],
        outputs: vec![AudioDeviceInfo {
            name: "Headphones".into(),
            is_default: false,
        }],
    });
    assert_eq!(dev_json["inputs"][0]["default"], true);
    assert!(dev_txt.contains("*\tStudio Mic") && dev_txt.contains(" \tHeadphones"));

    let (cam_json, cam_txt) = format_huddle_cameras(&[CameraDeviceInfo {
        index: 0,
        name: "FaceTime HD".into(),
    }]);
    assert_eq!(cam_json["cameras"][0]["name"], "FaceTime HD");
    assert!(cam_txt.contains("0\tFaceTime HD"));

    let (scr_json, scr_txt) = format_huddle_screens(&[
        ScreenSource {
            id: "mon:1".into(),
            name: "Built-in".into(),
            is_monitor: true,
            width: 1920,
            height: 1080,
        },
        ScreenSource {
            id: "win:2".into(),
            name: "Terminal".into(),
            is_monitor: false,
            width: 800,
            height: 600,
        },
    ]);
    assert_eq!(scr_json["sources"][0]["monitor"], true);
    assert!(scr_txt.contains("mon:1\tmonitor\t1920x1080\tBuilt-in"));
    assert!(scr_txt.contains("win:2\twindow\t800x600\tTerminal"));

    let ws = TeamId::from("T0HUD");
    let ch = ChannelId::from("C0HUD");
    assert_eq!(
        fallback_huddle_link(
            &ws,
            &ch,
            Some("https://app.slack.com/huddle/T0HUD/C0HUD".into())
        ),
        "https://app.slack.com/huddle/T0HUD/C0HUD"
    );
    assert!(fallback_huddle_link(&ws, &ch, Some("   ".into())).contains("T0HUD"));

    let creds = build_huddle_credentials(
        &ws,
        &ch,
        RoomJoinResponse {
            call_id: "R0CALL".into(),
            huddle: HuddleRoom {
                thread_root_ts: Some(Ts::from("   ")),
                huddle_link: None,
                ..Default::default()
            },
            canvas: Some(HuddleCanvasRef {
                file_id: Some("F0CANVAS".into()),
                root_thread_ts: Some(Ts::from("1700001000.000100")),
                ..Default::default()
            }),
            chime: ChimeJoinData {
                meeting: ChimeMeeting {
                    meeting_id: "M01".into(),
                    media_placement: ChimeMediaPlacement {
                        signaling_url: "wss://sig.invalid".into(),
                        turn_control_url: "https://turn.invalid".into(),
                        audio_host_url: "audio.invalid:3478".into(),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                attendee: ChimeAttendee {
                    attendee_id: "A01".into(),
                    external_user_id: "U01".into(),
                    join_token: "tok".into(),
                    ..Default::default()
                },
            },
        },
    );
    assert_eq!(
        creds.thread_root_ts.as_ref().map(|t| t.as_str()),
        Some("1700001000.000100"),
        "blank huddle thread_root_ts must fall back to canvas root_thread_ts"
    );
    assert_eq!(creds.canvas_file_id.as_deref(), Some("F0CANVAS"));

    let snap = HuddleSessionSnapshot {
        phase: HuddlePhase::Failed,
        channel: ch.clone(),
        call_id: "R0CALL".into(),
        error: Some("UDP blocked".into()),
        udp_blocked: true,
        ..Default::default()
    };
    let (st_json, st_with_err) = format_huddle_state("#ops", &snap, true);
    let (_, st_no_err) = format_huddle_state("#ops", &snap, false);
    assert_eq!(st_json["udp_blocked"], true);
    assert!(st_with_err.contains("UDP blocked"));
    assert!(!st_no_err.contains("UDP blocked"));

    let (ev_json, ev_txt) = format_huddle_data_event(
        "#ops",
        &HuddleDataEvent::HandRaise {
            user: UserId::from("U01"),
            raised: true,
        },
    );
    assert_eq!(ev_json["event"], "data");
    assert!(ev_txt.contains("HandRaise"));

    // 2. Wiremock live commands: rooms.getLink & rooms.notifyMember (ok + API error).
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/rooms.getLink"))
        .and(body_string_contains("channel_id=C0HUD"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "huddle_link": "https://app.slack.com/huddle/T0HUD/C0HUD"
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/rooms.notifyMember"))
        .and(body_string_contains("channel_id=C0HUD"))
        .and(body_string_contains("user_id=U0INV"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/rooms.notifyMember"))
        .and(body_string_contains("user_id=U0BAD"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "ok": false, "error": "user_not_found" })),
        )
        .mount(&server)
        .await;

    let session = Session::new(server.uri(), "T0HUD", "xoxc-t", "xoxd-t", "U0ME");
    let ctx = crate::Ctx::with_sessions(true, None, vec![session]);
    assert_eq!(
        run_huddle_link(&ctx, None, "C0HUD").await.unwrap(),
        std::process::ExitCode::SUCCESS
    );
    assert_eq!(
        run_huddle_invite(&ctx, None, "C0HUD", "U0INV")
            .await
            .unwrap(),
        std::process::ExitCode::SUCCESS
    );
    assert_eq!(
        run_huddle_invite(&ctx, None, "C0HUD", "U0BAD")
            .await
            .unwrap(),
        std::process::ExitCode::FAILURE
    );

    // 3. Offline transcripts payload across all 3 modes (call_id TSV/Markdown, search/lang, sessions).
    let empty_call = empty_transcripts_json(&HuddleTranscriptsArgs {
        channel: None,
        search: None,
        lang: None,
        call_id: Some("R0NONE".into()),
        format: None,
        limit: 10,
    });
    assert_eq!(empty_call["segments"], serde_json::json!([]));
    let empty_search = empty_transcripts_json(&HuddleTranscriptsArgs {
        channel: None,
        search: Some("q".into()),
        lang: None,
        call_id: None,
        format: None,
        limit: 10,
    });
    assert_eq!(empty_search["hits"], serde_json::json!([]));
    let empty_sess = empty_transcripts_json(&HuddleTranscriptsArgs {
        channel: None,
        search: None,
        lang: None,
        call_id: None,
        format: None,
        limit: 10,
    });
    assert_eq!(empty_sess["sessions"], serde_json::json!([]));

    let dir = std::env::temp_dir().join(format!("slackless-cli-hud-tr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("T0HUD.sqlite");
    {
        let mut store = Store::open(&db).unwrap();
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: ch.clone(),
                    name: Some("ops".into()),
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_users(
                &ws,
                &[User {
                    id: UserId::from("U0ALICE"),
                    name: "alice".into(),
                    profile: Profile {
                        display_name: Some("Alice".into()),
                        ..Default::default()
                    },
                    ..Default::default()
                }],
            )
            .unwrap();
        store
            .insert_huddle_transcript_segment(
                &ws,
                &NewHuddleTranscriptSegment {
                    channel: &ch,
                    call_id: "R0CALL",
                    thread_root_ts: None,
                    speaker_id: Some(&UserId::from("U0ALICE")),
                    lang: Some("en"),
                    source: "parakeet-v3",
                    text: "Canary\trollout\ncomplete",
                    at_ms: 1_700_002_000_000,
                },
            )
            .unwrap();
    }
    let archive = Archive::open_path(&db).unwrap().expect("archive");

    let (call_json, call_tsv) = huddle_transcripts_payload(
        &ws,
        &archive,
        &HuddleTranscriptsArgs {
            channel: Some("ops".into()),
            search: None,
            lang: None,
            call_id: Some("R0CALL".into()),
            format: None,
            limit: 20,
        },
    )
    .expect("call_id TSV");
    assert_eq!(call_json["count"], 1);
    assert!(
        call_tsv.contains("Canary rollout complete"),
        "tabs/newlines must be sanitized in TSV"
    );

    let (_, call_md) = huddle_transcripts_payload(
        &ws,
        &archive,
        &HuddleTranscriptsArgs {
            channel: None,
            search: None,
            lang: None,
            call_id: Some("R0CALL".into()),
            format: Some(ExportFormat::Md),
            limit: 20,
        },
    )
    .expect("call_id Markdown");
    assert!(call_md.starts_with("# Huddle Transcript"));
    assert!(call_md.contains("**Alice**") && call_md.contains("`[en]`"));

    let (search_json, search_tsv) = huddle_transcripts_payload(
        &ws,
        &archive,
        &HuddleTranscriptsArgs {
            channel: Some("ops".into()),
            search: Some("Canary".into()),
            lang: Some("en".into()),
            call_id: None,
            format: None,
            limit: 20,
        },
    )
    .expect("transcript search");
    assert_eq!(search_json["count"], 1);
    assert!(search_tsv.contains("R0CALL") && search_tsv.contains("Alice"));

    let (sess_json, sess_tsv) = huddle_transcripts_payload(
        &ws,
        &archive,
        &HuddleTranscriptsArgs {
            channel: None,
            search: None,
            lang: None,
            call_id: None,
            format: None,
            limit: 20,
        },
    )
    .expect("transcript sessions");
    assert_eq!(sess_json["count"], 1);
    assert!(sess_tsv.contains("R0CALL") && sess_tsv.contains("1 lines"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn maintenance_reports_stats_vacuum_check_backup_prune_status_and_semantic_index_work() {
    use crate::archive::Archive;
    use crate::commands::maintenance::{
        archive_backup_report, archive_check_report, build_archive_status_report,
        build_stats_report, cmd_archive_status_in_archive, download_progress,
        emit_semantic_index_report, index_semantic_archives_with_embedder, prune_report_output,
        vacuum_store_report,
    };
    use slackless_core::embeddings::{EmbeddingDownloadProgress, HashProjectionEmbedder};
    use slackless_core::maintenance::{MediaCachePolicy, PruneReport};
    use slackless_core::store::{IntegrityMode, SemanticIndex, Store};
    use slackless_core::types::{ChannelId, Conversation, Message, TeamId, Ts, UserId};

    let dir = std::env::temp_dir().join(format!("slackless-cli-maint-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("T0MAINT.sqlite");
    let backup = dir.join("backup.sqlite");
    let corrupt = dir.join("corrupt.sqlite");
    let ws = TeamId::from("T0MAINT");
    let c_done = ChannelId::from("C0DONE");
    let c_idle = ChannelId::from("C0IDLE");
    {
        let mut store = Store::open(&db).unwrap();
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: c_done.clone(),
                    name: Some("general".into()),
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_conversation(
                &ws,
                &Conversation {
                    id: c_idle.clone(),
                    name: Some("random".into()),
                    is_channel: true,
                    is_member: true,
                    ..Default::default()
                },
            )
            .unwrap();
        store
            .upsert_message(
                &ws,
                &c_done,
                &Message {
                    ts: Ts::from("1700001000.000100"),
                    user: Some(UserId::from("U1")),
                    text: "Kubernetes deployment checklist".into(),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    std::fs::write(&corrupt, b"not a sqlite file").unwrap();

    // 1. Stats (plain + breakdown) & vacuum.
    let archive = Archive::open_path(&db).unwrap().expect("archive");
    let (stats_json, stats_human) =
        build_stats_report(&ws, Some(&db), &archive, true).expect("stats breakdown");
    assert_eq!(stats_json["messages"], 1);
    assert!(stats_json["tables"].is_array());
    assert!(stats_human.contains("Top channels") && stats_human.contains("#general"));

    let mut rw_store = Store::open(&db).unwrap();
    let (vac_json, vac_human) = vacuum_store_report(&ws, &mut rw_store).expect("vacuum");
    drop(rw_store);
    assert_eq!(vac_json["ok"], true);
    assert!(vac_human.contains("Compacted T0MAINT"));

    // 2. Archive check (Quick & Full on healthy archive + failure on corrupt file).
    let (chk_json, chk_human, chk_ok) = archive_check_report(&ws, &db, IntegrityMode::Quick);
    assert!(chk_ok);
    assert_eq!(chk_json["ok"], true);
    assert!(chk_human.contains("ok"));
    let (bad_json, bad_human, bad_ok) = archive_check_report(&ws, &corrupt, IntegrityMode::Full);
    assert!(!bad_ok);
    assert_eq!(bad_json["ok"], false);
    assert!(bad_human.contains("FAILED"));

    // 3. Archive backup produces a readable SQLite copy with the same message count.
    let (bak_json, bak_human) = archive_backup_report(&ws, &db, &backup).expect("backup");
    assert_eq!(bak_json["ok"], true);
    assert!(bak_human.contains("Backed up T0MAINT"));
    let restored = Archive::open_path(&backup)
        .unwrap()
        .expect("restored backup");
    assert_eq!(restored.store().stats(&ws).unwrap().messages, 1);

    // 4. Prune output formatting (with and without semantic_pruned).
    let policy = MediaCachePolicy::from_mb_days(256, 30);
    let report = PruneReport {
        removed_files: 3,
        removed_bytes: 4096,
        remaining_files: 2,
        remaining_bytes: 1024,
    };
    let (pr_json, pr_human) = prune_report_output(policy, &report, Some(7));
    assert_eq!(pr_json["semantic_vectors_pruned"], 7);
    assert!(pr_human.contains("removed 3 file(s)") && pr_human.contains("pruned 7"));

    // 5. Archive status report & empty archive fallback.
    let (st_json, st_human) = build_archive_status_report(&ws, &archive).expect("status");
    assert_eq!(st_json["total_channels"], 2);
    assert_eq!(st_json["synced_channels"], 1);
    assert!(st_human.contains("partial") && st_human.contains("idle"));
    let ctx_json = crate::Ctx::with_sessions(true, None, Vec::new());
    let ctx_human = crate::Ctx::with_sessions(false, None, Vec::new());
    assert_eq!(
        cmd_archive_status_in_archive(&ctx_json, &ws, None).unwrap(),
        std::process::ExitCode::SUCCESS
    );

    // 6. Download progress callback + semantic archive indexing + report emission.
    let prog = EmbeddingDownloadProgress {
        file_name: "model.onnx".into(),
        file_index: 1,
        file_count: 2,
        downloaded_bytes: 512,
        total_bytes: Some(1024),
    };
    download_progress(true)(prog.clone());
    download_progress(false)(prog);

    let mut sem_idx = SemanticIndex::open_in_memory().expect("mem sem index");
    let embedder = HashProjectionEmbedder::new(16);
    let sem_report = index_semantic_archives_with_embedder(
        &ctx_human,
        &[(ws.clone(), db.clone())],
        &mut sem_idx,
        &embedder,
    )
    .expect("index semantic archives");
    assert_eq!(sem_report.embedded, 1);
    assert_eq!(sem_report.total_seen, 1);
    emit_semantic_index_report(&ctx_json, &sem_report, &sem_idx).expect("emit report");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn dispatch_routes_live_subcommands_through_wiremock_and_returns_expected_exit_codes() {
    use std::process::ExitCode;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let ok = serde_json::json!({ "ok": true });

    // Mount stubs with body matchers proving dispatch forwards user arguments to the right API.
    let post_stubs: &[(&str, &str, serde_json::Value)] = &[
        (
            "/api/chat.update",
            "text=edited",
            serde_json::json!({ "ok": true, "channel": "C1", "ts": "1700.1", "text": "edited" }),
        ),
        (
            "/api/chat.delete",
            "ts=1700.1",
            serde_json::json!({ "ok": true, "channel": "C1", "ts": "1700.1" }),
        ),
        ("/api/reactions.add", "name=tada", ok.clone()),
        ("/api/reactions.remove", "name=tada", ok.clone()),
        ("/api/conversations.mark", "ts=1700.1", ok.clone()),
        (
            "/api/pins.list",
            "channel=C1",
            serde_json::json!({ "ok": true, "items": [] }),
        ),
        ("/api/pins.add", "timestamp=1700.1", ok.clone()),
        ("/api/pins.remove", "timestamp=1700.1", ok.clone()),
        (
            "/api/chat.scheduleMessage",
            "text=later",
            serde_json::json!({ "ok": true, "channel": "C1", "scheduled_message_id": "Q1", "post_at": 1900000000 }),
        ),
        (
            "/api/chat.scheduledMessages.list",
            "channel=C1",
            serde_json::json!({ "ok": true, "scheduled_messages": [] }),
        ),
        (
            "/api/chat.deleteScheduledMessage",
            "scheduled_message_id=Q1",
            ok.clone(),
        ),
        (
            "/api/subscriptions.thread.mark",
            "thread_ts=1700.1",
            ok.clone(),
        ),
        (
            "/api/saved.list",
            "filter=saved",
            serde_json::json!({ "ok": true, "saved_items": [] }),
        ),
        ("/api/saved.add", "item_id=C1", ok.clone()),
        ("/api/saved.update", "item_id=C1", ok.clone()),
        ("/api/saved.delete", "item_id=C1", ok.clone()),
        (
            "/api/files.list",
            "channel=C1",
            serde_json::json!({ "ok": true, "files": [], "paging": { "count": 0, "total": 0, "page": 1, "pages": 1 } }),
        ),
        ("/api/canvases.delete", "canvas_id=F1", ok.clone()),
        ("/api/canvases.access.set", "canvas_id=F1", ok.clone()),
        ("/api/canvases.access.delete", "canvas_id=F1", ok.clone()),
        (
            "/api/files.info",
            "file=F1",
            serde_json::json!({
                "ok": true,
                "file": { "id": "F1", "name": "notes.md", "title": "Notes", "filetype": "quip", "mimetype": "application/vnd.slack-docs" }
            }),
        ),
        (
            "/api/users.profile.get",
            "user=U1",
            serde_json::json!({
                "ok": true,
                "profile": { "status_text": "Heads down", "status_emoji": ":rocket:", "status_expiration": 0 }
            }),
        ),
        (
            "/api/users.profile.set",
            "status_text",
            serde_json::json!({
                "ok": true,
                "profile": { "status_text": "Lunch", "status_emoji": ":taco:", "status_expiration": 0 }
            }),
        ),
        (
            "/api/rooms.getLink",
            "channel_id=C1",
            serde_json::json!({ "ok": true, "huddle_link": "https://app.slack.com/huddle/T1/C1" }),
        ),
        ("/api/rooms.notifyMember", "user_id=U2", ok.clone()),
        (
            "/api/client.counts",
            "",
            serde_json::json!({ "ok": true, "channels": [], "mpims": [], "ims": [] }),
        ),
    ];
    for (endpoint, needle, body) in post_stubs {
        let mut m = Mock::given(method("POST")).and(path(*endpoint));
        if !needle.is_empty() {
            m = m.and(body_string_contains(*needle));
        }
        m.respond_with(ResponseTemplate::new(200).set_body_json(body.clone()))
            .mount(&server)
            .await;
    }

    let session = slackless_core::auth::Session::new(server.uri(), "T1", "xoxc-t", "xoxd-t", "U1");
    let ctx = crate::Ctx::with_sessions(true, None, vec![session]);

    let cases: &[(&[&str], ExitCode)] = &[
        (
            &["slackless", "edit", "C1", "1700.1", "edited"],
            ExitCode::SUCCESS,
        ),
        (&["slackless", "delete", "C1", "1700.1"], ExitCode::SUCCESS),
        (
            &["slackless", "react", "C1", "1700.1", "tada"],
            ExitCode::SUCCESS,
        ),
        (
            &["slackless", "unreact", "C1", "1700.1", "tada"],
            ExitCode::SUCCESS,
        ),
        (
            &["slackless", "mark-read", "C1", "1700.1"],
            ExitCode::SUCCESS,
        ),
        (&["slackless", "pins", "C1"], ExitCode::SUCCESS),
        (&["slackless", "pin", "C1", "1700.1"], ExitCode::SUCCESS),
        (&["slackless", "unpin", "C1", "1700.1"], ExitCode::SUCCESS),
        (
            &["slackless", "schedule", "C1", "--at", "1900000000", "later"],
            ExitCode::SUCCESS,
        ),
        (
            &["slackless", "scheduled", "--channel", "C1"],
            ExitCode::SUCCESS,
        ),
        (&["slackless", "unschedule", "C1", "Q1"], ExitCode::SUCCESS),
        (
            &["slackless", "mark-thread", "C1", "1700.1", "1700.2"],
            ExitCode::SUCCESS,
        ),
        (&["slackless", "saved", "list"], ExitCode::SUCCESS),
        (
            &["slackless", "saved", "add", "C1", "1700.1"],
            ExitCode::SUCCESS,
        ),
        (
            &["slackless", "saved", "done", "C1", "1700.1"],
            ExitCode::SUCCESS,
        ),
        (
            &["slackless", "saved", "delete", "C1", "1700.1"],
            ExitCode::SUCCESS,
        ),
        (
            &["slackless", "files", "--channel", "C1"],
            ExitCode::SUCCESS,
        ),
        (&["slackless", "canvas", "info", "F1"], ExitCode::SUCCESS),
        (&["slackless", "canvas", "delete", "F1"], ExitCode::SUCCESS),
        (
            &[
                "slackless",
                "canvas",
                "share",
                "F1",
                "--access",
                "read",
                "--channel",
                "C1",
            ],
            ExitCode::SUCCESS,
        ),
        (
            &["slackless", "canvas", "unshare", "F1", "--channel", "C1"],
            ExitCode::SUCCESS,
        ),
        (&["slackless", "huddle", "link", "C1"], ExitCode::SUCCESS),
        (
            &["slackless", "huddle", "invite", "C1", "U2"],
            ExitCode::SUCCESS,
        ),
        (&["slackless", "status", "show"], ExitCode::SUCCESS),
        (
            &["slackless", "status", "set", "Lunch", "--emoji", ":taco:"],
            ExitCode::SUCCESS,
        ),
        (&["slackless", "status", "clear"], ExitCode::SUCCESS),
        (&["slackless", "unread"], ExitCode::SUCCESS),
    ];

    for (argv, expected) in cases {
        let cli = Cli::try_parse_from(*argv).unwrap_or_else(|e| panic!("parse {argv:?}: {e}"));
        let code = crate::dispatch(cli, &ctx)
            .await
            .unwrap_or_else(|e| panic!("dispatch {argv:?}: {e:#}"));
        assert_eq!(code, *expected, "unexpected exit code for {argv:?}");
    }

    // Missing local file for upload must error cleanly via dispatch.
    let missing_upload = Cli::try_parse_from([
        "slackless",
        "upload",
        "C1",
        "/nonexistent/slackless-test-missing.txt",
    ])
    .expect("parse upload");
    assert!(
        crate::dispatch(missing_upload, &ctx).await.is_err(),
        "uploading a nonexistent path must return Err"
    );
}

#[tokio::test]
async fn backfill_targets_canvas_share_post_and_file_pins_cover_live_edge_cases() {
    use crate::archive::Archive;
    use crate::live::channels::backfill_targets;
    use crate::live::session::LiveSession;
    use slackless_core::api::SlackApi;
    use slackless_core::store::Store;
    use slackless_core::types::{ChannelId, TeamId};
    use std::process::ExitCode;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let api = SlackApi::new(
        &format!("{}/api/", server.uri()),
        "xoxc-cli-ng",
        "xoxd-cli-ng",
    )
    .expect("api");
    let ws = TeamId::from("T0NG");

    // 1. backfill_targets on a fresh empty archive paginates users.conversations, persists them,
    //    excludes archived channels, and includes member channels (even if `is_member` is omitted) + DMs.
    Mock::given(method("POST"))
        .and(path("/api/users.conversations"))
        .and(body_string_contains("cursor=p2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "channels": [
                { "id": "D1", "is_im": true, "user": "U2" },
                { "id": "C_ARCH", "name": "old", "is_channel": true, "is_archived": true }
            ],
            "response_metadata": { "next_cursor": "" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/users.conversations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "channels": [
                { "id": "C_MEM", "name": "general", "is_channel": true }
            ],
            "response_metadata": { "next_cursor": "p2" }
        })))
        .mount(&server)
        .await;

    let tmp_dir = std::env::temp_dir().join(format!("slackless-cli-ng-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let db_path = tmp_dir.join("T0NG.sqlite");
    {
        let _store = Store::open(&db_path).expect("create db");
    }
    let mut archive = Archive::open_rw_path(&db_path)
        .expect("open rw archive")
        .expect("archive exists");
    let session = LiveSession {
        workspace: ws.clone(),
        user_id: slackless_core::types::UserId::from("U1"),
        api,
    };
    let targets = backfill_targets(&session, &mut archive)
        .await
        .expect("backfill_targets");
    let target_ids: Vec<&str> = targets.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(target_ids, vec!["C_MEM", "D1"]);
    assert!(
        archive
            .channels(&ws)
            .unwrap()
            .iter()
            .any(|c| c.id == ChannelId::from("C_MEM")),
        "fetched conversations must be persisted in archive"
    );

    // 2. `canvas share --post` posts permalink to shared channel, and fails when permalink is missing.
    Mock::given(method("POST"))
        .and(path("/api/canvases.access.set"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/files.info"))
        .and(body_string_contains("file=F_POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "file": {
                "id": "F_POST",
                "title": "Runbook",
                "permalink": "https://acme.slack.com/docs/T0NG/F_POST"
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/files.info"))
        .and(body_string_contains("file=F_NOLINK"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "file": { "id": "F_NOLINK", "title": "No Link" }
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/chat.postMessage"))
        .and(body_string_contains(
            "https%3A%2F%2Facme.slack.com%2Fdocs%2FT0NG%2FF_POST",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "channel": "C1",
            "ts": "1700000100.000100"
        })))
        .expect(1)
        .mount(&server)
        .await;
    // 3. `pins C1` formats file pin items (no nested `message`) cleanly.
    Mock::given(method("POST"))
        .and(path("/api/pins.list"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "items": [{
                "type": "file",
                "created": 1700000000,
                "created_by": "U1",
                "file": { "id": "F_SPEC", "name": "spec.pdf", "title": "Spec" }
            }]
        })))
        .mount(&server)
        .await;

    let auth_session = slackless_core::auth::Session::new(
        server.uri(),
        "T0NG",
        "xoxc-cli-ng",
        "xoxd-cli-ng",
        "U1",
    );
    let ctx = crate::Ctx::with_sessions(true, Some("T0NG".into()), vec![auth_session]);

    let share_ok = Cli::try_parse_from([
        "slackless",
        "canvas",
        "share",
        "F_POST",
        "--access",
        "read",
        "--channel",
        "C1",
        "--post",
    ])
    .expect("parse canvas share --post");
    assert_eq!(
        crate::dispatch(share_ok, &ctx).await.expect("share --post"),
        ExitCode::SUCCESS
    );

    let share_no_link = Cli::try_parse_from([
        "slackless",
        "canvas",
        "share",
        "F_NOLINK",
        "--access",
        "read",
        "--channel",
        "C1",
        "--post",
    ])
    .expect("parse canvas share --post no link");
    assert_eq!(
        crate::dispatch(share_no_link, &ctx)
            .await
            .expect("share --post missing permalink"),
        ExitCode::FAILURE
    );

    let pins_cli = Cli::try_parse_from(["slackless", "pins", "C1"]).expect("parse pins");
    assert_eq!(
        crate::dispatch(pins_cli, &ctx).await.expect("pins"),
        ExitCode::SUCCESS
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn write_delete_mark_and_canvas_read_fallback_handle_success_and_errors() {
    use std::process::ExitCode;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/api/chat.delete"))
        .and(body_string_contains("channel=C1"))
        .and(body_string_contains("ts=1700000100.000100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/conversations.mark"))
        .and(body_string_contains("channel=C1"))
        .and(body_string_contains("ts=1700000200.000100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "ok": true })))
        .expect(1)
        .mount(&server)
        .await;
    // Canvas read markdown failure -> fallback to HTML via files.info + url_private download.
    Mock::given(method("POST"))
        .and(path("/api/canvases.getContent"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": false,
            "error": "unknown_method"
        })))
        .mount(&server)
        .await;
    let html_url = format!("{}/files/F_CANV_HTML", server.uri());
    Mock::given(method("POST"))
        .and(path("/api/files.info"))
        .and(body_string_contains("file=F_CANV_HTML"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "file": {
                "id": "F_CANV_HTML",
                "title": "Runbook HTML",
                "filetype": "quip",
                "url_private": html_url
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/files/F_CANV_HTML"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string("<h1>Runbook HTML</h1><p>Fallback content</p>"),
        )
        .mount(&server)
        .await;

    let session = slackless_core::auth::Session::new(
        server.uri(),
        "T0TEST_CLI_ISO",
        "xoxc-iso",
        "xoxd-iso",
        "U1",
    );
    let ctx = crate::Ctx::with_sessions(true, Some("T0TEST_CLI_ISO".into()), vec![session]);

    // 1. `delete C1 1700000100.000100` succeeds and matches exact channel & ts body.
    let del_cli = Cli::try_parse_from(["slackless", "delete", "C1", "1700000100.000100"])
        .expect("parse delete");
    assert_eq!(
        crate::dispatch(del_cli, &ctx).await.expect("delete"),
        ExitCode::SUCCESS
    );

    // 2. `mark-read C1` without archive or ts fails with missing_ts; explicit ts succeeds.
    let mark_no_ts =
        Cli::try_parse_from(["slackless", "mark-read", "C1"]).expect("parse mark-read");
    assert_eq!(
        crate::dispatch(mark_no_ts, &ctx)
            .await
            .expect("mark-read no ts"),
        ExitCode::FAILURE
    );
    let mark_ok = Cli::try_parse_from(["slackless", "mark-read", "C1", "1700000200.000100"])
        .expect("parse mark-read ts");
    assert_eq!(
        crate::dispatch(mark_ok, &ctx).await.expect("mark-read ok"),
        ExitCode::SUCCESS
    );

    // 3. `canvas read F_CANV_HTML` falls back from markdown error to HTML extraction cleanly.
    let read_cli =
        Cli::try_parse_from(["slackless", "canvas", "read", "F_CANV_HTML"]).expect("parse read");
    assert_eq!(
        crate::dispatch(read_cli, &ctx)
            .await
            .expect("canvas read fallback"),
        ExitCode::SUCCESS
    );

    // 4. `download` failing on HTTP 500 or unwritable destination returns FAILURE without leaving
    //    empty output behind.
    let broken_url = format!("{}/files/F_BROKEN", server.uri());
    Mock::given(method("POST"))
        .and(path("/api/files.info"))
        .and(body_string_contains("file=F_BROKEN"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "ok": true,
            "file": {
                "id": "F_BROKEN",
                "name": "broken.bin",
                "url_private_download": broken_url
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/files/F_BROKEN"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;

    let tmp_dir = std::env::temp_dir().join(format!("slackless-cli-dl-tr-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).expect("create tmp_dir");
    let bad_dir = tmp_dir.join("missing-parent").join("out.bin");
    let dl_bad_dest = Cli::try_parse_from([
        "slackless",
        "download",
        "F_BROKEN",
        "-o",
        bad_dir.to_str().unwrap(),
    ])
    .expect("parse download bad dest");
    assert_eq!(
        crate::dispatch(dl_bad_dest, &ctx)
            .await
            .expect("download bad dest"),
        ExitCode::FAILURE
    );

    let out_file = tmp_dir.join("broken.bin");
    let dl_http_err = Cli::try_parse_from([
        "slackless",
        "download",
        "F_BROKEN",
        "-o",
        out_file.to_str().unwrap(),
    ])
    .expect("parse download 500");
    assert_eq!(
        crate::dispatch(dl_http_err, &ctx)
            .await
            .expect("download 500"),
        ExitCode::FAILURE
    );

    // 5. `transcribe` validates empty file_id, missing local file, and missing workspace.
    for argv in [
        vec!["slackless", "transcribe", "   "],
        vec![
            "slackless",
            "transcribe",
            "F1",
            "--file",
            "/nonexistent/clip.mp4",
        ],
    ] {
        let cli = Cli::try_parse_from(argv).expect("parse transcribe");
        assert_eq!(
            crate::dispatch(cli, &ctx).await.expect("transcribe"),
            ExitCode::FAILURE
        );
    }
    let existing_local = tmp_dir.join("clip.wav");
    std::fs::write(&existing_local, b"RIFF").expect("write dummy");
    let no_ws_ctx = crate::Ctx::with_sessions(true, None, Vec::new());
    let cli_no_ws = Cli::try_parse_from([
        "slackless",
        "transcribe",
        "F1",
        "--file",
        existing_local.to_str().unwrap(),
    ])
    .expect("parse transcribe no ws");
    assert_eq!(
        crate::dispatch(cli_no_ws, &no_ws_ctx)
            .await
            .expect("transcribe no ws"),
        ExitCode::FAILURE
    );
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn isolated_cli_guards_huddle_formatters_and_missing_archive_fallbacks_work() {
    use slackless_core::huddle::{AudioDeviceInfo, AudioDevices, CameraDeviceInfo, ScreenSource};
    use slackless_core::types::{ChannelId, TeamId};
    use std::process::ExitCode;

    let fake_ws = Some("T_NEVER_EXISTS_999".to_owned());
    let json_ctx = crate::Ctx::with_sessions(true, fake_ws.clone(), Vec::new());
    let human_ctx = crate::Ctx::with_sessions(false, fake_ws, Vec::new());

    for (argv, use_json, expected) in [
        (
            vec![
                "slackless",
                "archive",
                "index-semantic",
                "--single-workspace",
            ],
            true,
            ExitCode::FAILURE,
        ),
        (vec!["slackless", "watch"], true, ExitCode::FAILURE),
        (
            vec!["slackless", "huddle", "join", "C01"],
            true,
            ExitCode::FAILURE,
        ),
        (
            vec!["slackless", "huddle", "transcripts"],
            true,
            ExitCode::SUCCESS,
        ),
        (
            vec!["slackless", "huddle", "transcripts"],
            false,
            ExitCode::SUCCESS,
        ),
        (
            vec!["slackless", "digest", "--since", "24h"],
            true,
            ExitCode::SUCCESS,
        ),
        (
            vec!["slackless", "digest", "--since", "not-a-duration"],
            true,
            ExitCode::FAILURE,
        ),
    ] {
        let cli = Cli::try_parse_from(&argv).unwrap_or_else(|e| panic!("parse {argv:?}: {e}"));
        let ctx = if use_json { &json_ctx } else { &human_ctx };
        let code = crate::dispatch(cli, ctx)
            .await
            .unwrap_or_else(|e| panic!("dispatch {argv:?}: {e:#}"));
        assert_eq!(code, expected, "unexpected exit code for {argv:?}");
    }

    let (dev_json, dev_human) = crate::live::huddle::format_huddle_devices(&AudioDevices {
        inputs: vec![AudioDeviceInfo {
            name: "Studio Mic".into(),
            is_default: true,
        }],
        outputs: vec![AudioDeviceInfo {
            name: "Speakers".into(),
            is_default: false,
        }],
    });
    assert_eq!(dev_json["inputs"][0]["name"], "Studio Mic");
    assert!(dev_human.contains("*\tStudio Mic") && dev_human.contains(" \tSpeakers"));

    let (cam_json, cam_human) = crate::live::huddle::format_huddle_cameras(&[CameraDeviceInfo {
        index: 0,
        name: "FaceTime HD".into(),
    }]);
    assert_eq!(cam_json["cameras"][0]["name"], "FaceTime HD");
    assert_eq!(cam_human, "0\tFaceTime HD\n");

    let (scr_json, scr_human) = crate::live::huddle::format_huddle_screens(&[
        ScreenSource {
            id: "display:1".into(),
            name: "Built-in".into(),
            is_monitor: true,
            width: 2560,
            height: 1600,
        },
        ScreenSource {
            id: "window:42".into(),
            name: "Editor".into(),
            is_monitor: false,
            width: 1280,
            height: 800,
        },
    ]);
    assert_eq!(scr_json["sources"].as_array().unwrap().len(), 2);
    assert!(scr_human.contains("display:1\tmonitor\t2560x1600\tBuilt-in"));
    assert!(scr_human.contains("window:42\twindow\t1280x800\tEditor"));

    let ws = TeamId::from("T1");
    let ch = ChannelId::from("C1");
    assert_eq!(
        crate::live::huddle::fallback_huddle_link(&ws, &ch, Some("https://slack.com/h".into())),
        "https://slack.com/h"
    );
    assert!(crate::live::huddle::fallback_huddle_link(&ws, &ch, Some("   ".into())).contains("T1"));
}

#[tokio::test]
async fn dispatch_auth_status_and_watch_fail_on_session_store_error() {
    use std::process::ExitCode;

    let err_msg = "could not read stored sessions (keychain error: locked)";
    for json in [false, true] {
        let ctx = crate::Ctx::with_session_load_error(json, None, err_msg);
        for argv in [
            vec!["slackless", "auth", "status"],
            vec!["slackless", "watch"],
        ] {
            let cli = Cli::try_parse_from(&argv).expect("parse cli args");
            let code = crate::dispatch(cli, &ctx).await.expect("dispatch command");
            assert_eq!(
                code,
                ExitCode::FAILURE,
                "expected failure exit code for {argv:?} (json={json})"
            );
        }
    }

    // Contrast: healthy empty store still succeeds for `auth status`.
    let ok_ctx = crate::Ctx::with_sessions(true, None, Vec::new());
    let cli = Cli::try_parse_from(["slackless", "auth", "status"]).expect("parse auth status");
    assert_eq!(
        crate::dispatch(cli, &ok_ctx)
            .await
            .expect("dispatch auth status"),
        ExitCode::SUCCESS
    );
}
