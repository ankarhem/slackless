use std::process::ExitCode;

use anyhow::{Context, Result};
use slackless_core::auth::{AI_SUMMARY_API_KEY_ACCOUNT, SecretStore};
use slackless_core::summarize::{
    AiProvider, AiSummaryConfig, SummaryTarget, load_channel_target, load_thread_target,
    load_transcript_target, summarize,
};
use slackless_core::types::time::now_epoch_secs;
use slackless_core::types::{FileId, TeamId, Ts};

use crate::archive::Archive;
use crate::cli::SummarizeArgs;
use crate::commands::browse::{catchup_briefing, catchup_scope, parse_catchup_window};
use crate::commands::raw_channel_id;
use crate::output::{fail_no_archive, fail_no_workspace};
use crate::{Ctx, fail, output};

fn infer_provider_from_endpoint(endpoint: Option<&str>) -> AiProvider {
    let Some(raw) = endpoint else {
        return AiProvider::Ollama;
    };
    let Ok(parsed) = slackless_core::summarize::validate_base_url(raw) else {
        return AiProvider::Custom;
    };
    if parsed.scheme() == "https"
        && parsed
            .host_str()
            .is_some_and(|h| h.eq_ignore_ascii_case("api.openai.com"))
    {
        return AiProvider::OpenAi;
    }
    if slackless_core::summarize::is_loopback_url(&parsed) {
        match parsed.port() {
            Some(1234) => return AiProvider::LmStudio,
            Some(11434) => return AiProvider::Ollama,
            _ => {}
        }
    }
    AiProvider::Custom
}

fn resolve_ai_config(args: &SummarizeArgs) -> Result<AiSummaryConfig, String> {
    resolve_ai_config_with(
        args,
        |name| std::env::var(name).ok(),
        || {
            SecretStore::new()
                .ok()
                .and_then(|store| store.get(AI_SUMMARY_API_KEY_ACCOUNT).ok().flatten())
        },
    )
}

/// [`resolve_ai_config`] reading the environment through `env` and the stored key through
/// `stored_key`, so tests need not touch the process environment or the Keychain.
fn resolve_ai_config_with(
    args: &SummarizeArgs,
    env: impl Fn(&str) -> Option<String>,
    stored_key: impl FnOnce() -> Option<String>,
) -> Result<AiSummaryConfig, String> {
    let endpoint_trimmed = args
        .endpoint
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let provider = match args.provider {
        Some(p) => AiProvider::from(p),
        None => infer_provider_from_endpoint(endpoint_trimmed),
    };

    let base_url = endpoint_trimmed
        .map(str::to_owned)
        .unwrap_or_else(|| provider.default_base_url().to_owned());

    let model = args
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| provider.default_model().to_owned());

    let api_key = if let Some(var_name) = args
        .api_key_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        match env(var_name) {
            Some(val) if !val.trim().is_empty() => Some(val.trim().to_owned()),
            _ => {
                return Err(format!(
                    "environment variable `{var_name}` (passed to --api-key-env) is unset or empty"
                ));
            }
        }
    } else if provider.requires_api_key() {
        env("OPENAI_API_KEY")
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .or_else(stored_key)
    } else {
        None
    };

    let config = AiSummaryConfig {
        provider,
        base_url,
        model,
        api_key,
        timeout_secs: args.timeout,
        ..AiSummaryConfig::default()
    };
    config.validate().map_err(|err| err.to_string())?;
    Ok(config)
}

pub(crate) async fn cmd_summarize(
    ctx: &Ctx,
    workspace: Option<&TeamId>,
    args: &SummarizeArgs,
) -> Result<ExitCode> {
    let config = match resolve_ai_config(args) {
        Ok(cfg) => cfg,
        Err(msg) => return Ok(fail(ctx, "invalid_config", &msg)),
    };

    if args.catchup {
        let now_secs = now_epoch_secs();
        let window = match parse_catchup_window(args.since.as_deref(), now_secs) {
            Ok(w) => w,
            Err(msg) => return Ok(fail(ctx, "invalid_args", &msg)),
        };
        let (archives, self_users) = catchup_scope(ctx.sessions(), workspace, args.all_workspaces);
        if archives.is_empty() {
            return Ok(fail_no_workspace(ctx, "summarizing the catch-up"));
        }
        let briefing = catchup_briefing(&archives, &self_users, window, now_secs, args.limit)?;
        return run_summarize_target(ctx, &config, SummaryTarget::CatchUp { briefing }).await;
    }

    let Some(workspace) = workspace else {
        return Ok(fail_no_workspace(ctx, "summarizing"));
    };
    let archive = Archive::open(workspace)
        .with_context(|| format!("opening local archive for {workspace}"))?;
    cmd_summarize_in_archive(ctx, workspace, archive.as_ref(), &config, args).await
}

pub(crate) async fn cmd_summarize_in_archive(
    ctx: &Ctx,
    workspace: &TeamId,
    archive: Option<&Archive>,
    config: &AiSummaryConfig,
    args: &SummarizeArgs,
) -> Result<ExitCode> {
    if let Some(file_id) = args.transcript.as_deref() {
        let Some(archive) = archive else {
            return Ok(fail_no_archive(ctx, workspace));
        };
        let fid = FileId::from(file_id);
        let target = match load_transcript_target(archive.store(), workspace, &fid) {
            Ok(t) => t,
            Err(err) => return Ok(fail(ctx, "not_found", &err.to_string())),
        };
        return run_summarize_target(ctx, config, target).await;
    }

    let Some(channel_arg) = args.channel.as_deref() else {
        return Ok(fail(
            ctx,
            "invalid_args",
            "provide a <CHANNEL> (optionally with --thread <TS>), --transcript <FILE_ID>, or --catchup",
        ));
    };

    let Some(archive) = archive else {
        return Ok(fail_no_archive(ctx, workspace));
    };

    let resolved = archive
        .resolve_channel(workspace, channel_arg)
        .with_context(|| format!("resolving channel {channel_arg}"))?;
    let channel_id = resolved
        .as_ref()
        .map_or_else(|| raw_channel_id(channel_arg), |row| row.id.clone());

    let target = if let Some(thread_ts_arg) = args.thread.as_deref() {
        let thread_ts = Ts::from(thread_ts_arg.to_owned());
        match load_thread_target(archive.store(), workspace, &channel_id, &thread_ts) {
            Ok(t) => t,
            Err(err) => return Ok(fail(ctx, "empty_input", &err.to_string())),
        }
    } else {
        match load_channel_target(archive.store(), workspace, &channel_id, args.limit) {
            Ok(t) => t,
            Err(err) => return Ok(fail(ctx, "empty_input", &err.to_string())),
        }
    };

    run_summarize_target(ctx, config, target).await
}

async fn run_summarize_target(
    ctx: &Ctx,
    config: &AiSummaryConfig,
    target: SummaryTarget,
) -> Result<ExitCode> {
    match summarize(config, &target).await {
        Ok(res) => {
            let mut human = format!(
                "{} [{} · {}]\n\n{}\n",
                res.title,
                res.provider.short_label(),
                res.model,
                res.summary
            );
            if res.truncated {
                human.push_str("\n(input truncated to fit model context budget)\n");
            }
            output::emit(ctx.json, &res, &human);
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => Ok(fail(ctx, "summarize_failed", &err.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    use slackless_core::store::Store;
    use slackless_core::types::{ChannelId, Conversation, Message, TranscriptCue, User};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::cli::{Cli, Commands};

    fn seeded_archive() -> (TeamId, Archive) {
        let ws = TeamId::from("T1");
        let mut store = Store::open_in_memory().expect("in-memory store");
        store
            .upsert_conversations(
                &ws,
                &[Conversation {
                    id: ChannelId::from("C1"),
                    name: Some("engineering".to_owned()),
                    is_channel: true,
                    ..Conversation::default()
                }],
            )
            .expect("upsert conv");
        store
            .upsert_users(
                &ws,
                &[User {
                    id: slackless_core::types::UserId::from("U1"),
                    name: "alice".to_owned(),
                    real_name: Some("Alice".to_owned()),
                    ..User::default()
                }],
            )
            .expect("upsert user");
        store
            .upsert_messages(
                &ws,
                &ChannelId::from("C1"),
                &[
                    Message {
                        ts: Ts::from("1750000001.000100"),
                        user: Some(slackless_core::types::UserId::from("U1")),
                        text: "Root: should we enable local AI summaries?".to_owned(),
                        thread_ts: Some(Ts::from("1750000001.000100")),
                        reply_count: Some(1),
                        ..Message::default()
                    },
                    Message {
                        ts: Ts::from("1750000002.000100"),
                        user: Some(slackless_core::types::UserId::from("U1")),
                        text: "Decision: yes, ship with Ollama and OpenAI presets.".to_owned(),
                        thread_ts: Some(Ts::from("1750000001.000100")),
                        ..Message::default()
                    },
                ],
            )
            .expect("upsert msgs");
        store
            .upsert_file_transcript_with_cues(
                &ws,
                &FileId::from("F99"),
                "local",
                "Intro and launch checklist.",
                &[
                    TranscriptCue {
                        start_secs: 0.0,
                        end_secs: 4.0,
                        text: "Intro.".to_owned(),
                    },
                    TranscriptCue {
                        start_secs: 65.0,
                        end_secs: 70.0,
                        text: "Launch checklist approved.".to_owned(),
                    },
                ],
            )
            .expect("upsert transcript");
        (ws, Archive::from_store(store))
    }

    #[test]
    fn cli_parses_summarize_variants() {
        let cli = Cli::try_parse_from([
            "slackless",
            "summarize",
            "#engineering",
            "--thread",
            "1750000001.000100",
            "--endpoint",
            "http://localhost:11434/v1",
            "--model",
            "llama3.2",
            "--json",
        ])
        .expect("parse thread");
        assert!(cli.json);
        match cli.command {
            Commands::Summarize(args) => {
                assert_eq!(args.channel.as_deref(), Some("#engineering"));
                assert_eq!(args.thread.as_deref(), Some("1750000001.000100"));
                assert_eq!(args.model.as_deref(), Some("llama3.2"));
            }
            _ => panic!("expected Summarize command"),
        }

        let cli_tr = Cli::try_parse_from([
            "slackless",
            "summarize",
            "--transcript",
            "F99",
            "--api-key-env",
            "MY_LLM_KEY",
        ])
        .expect("parse transcript");
        match cli_tr.command {
            Commands::Summarize(args) => {
                assert_eq!(args.transcript.as_deref(), Some("F99"));
                assert_eq!(args.api_key_env.as_deref(), Some("MY_LLM_KEY"));
            }
            _ => panic!("expected Summarize command"),
        }

        let cli_cu = Cli::try_parse_from(["slackless", "summarize", "--catchup", "--since", "24h"])
            .expect("parse catchup");
        match cli_cu.command {
            Commands::Summarize(args) => {
                assert!(args.catchup);
                assert_eq!(args.since.as_deref(), Some("24h"));
            }
            _ => panic!("expected Summarize command"),
        }
    }

    #[test]
    fn resolve_ai_config_rejects_bad_url_and_missing_env_var() {
        let bad_url = SummarizeArgs {
            channel: Some("#eng".to_owned()),
            thread: None,
            transcript: None,
            catchup: false,
            since: None,
            all_workspaces: false,
            limit: 50,
            provider: Some(crate::cli::AiProviderArg::Custom),
            endpoint: Some("file:///etc/passwd".to_owned()),
            model: Some("m".to_owned()),
            api_key_env: None,
            timeout: 30,
        };
        // The environment and the stored key are the test's own, never the machine's.
        let env = |name: &str| (name == "SLACKLESS_TEST_KEY").then(|| " sk-test ".to_owned());
        let resolve = |args: &SummarizeArgs| resolve_ai_config_with(args, env, || None);
        assert!(resolve(&bad_url).is_err());

        let missing_env = SummarizeArgs {
            channel: Some("#eng".to_owned()),
            thread: None,
            transcript: None,
            catchup: false,
            since: None,
            all_workspaces: false,
            limit: 50,
            provider: Some(crate::cli::AiProviderArg::Ollama),
            endpoint: None,
            model: Some("llama3.2".to_owned()),
            api_key_env: Some("SLACKLESS_DEFINITELY_UNSET_KEY_987654".to_owned()),
            timeout: 30,
        };
        let err = resolve(&missing_env).expect_err("unset env must error");
        assert!(err.contains("SLACKLESS_DEFINITELY_UNSET_KEY_987654"));

        // The key from a named variable (trimmed), and the model and timeout asked for, reach the
        // config.
        let cfg = resolve(&SummarizeArgs {
            model: Some("custom-model".to_owned()),
            api_key_env: Some("SLACKLESS_TEST_KEY".to_owned()),
            timeout: 7,
            ..missing_env
        })
        .expect("a set variable resolves");
        assert_eq!(cfg.model, "custom-model");
        assert_eq!(cfg.timeout_secs, 7);
        assert_eq!(cfg.api_key.as_deref(), Some("sk-test"));
    }

    /// The API key comes from the named variable (blank counts as unset); otherwise, for a
    /// provider that needs one, from `OPENAI_API_KEY` (blank skipped) and then the stored key.
    #[test]
    fn resolve_ai_config_takes_the_key_from_the_named_variable_then_openai_then_the_store() {
        use crate::cli::AiProviderArg::{Ollama, Openai};
        let args = |provider, api_key_env: Option<&str>| SummarizeArgs {
            channel: Some("#eng".to_owned()),
            thread: None,
            transcript: None,
            catchup: false,
            since: None,
            all_workspaces: false,
            limit: 50,
            provider: Some(provider),
            endpoint: None,
            model: Some("m".to_owned()),
            api_key_env: api_key_env.map(str::to_owned),
            timeout: 30,
        };
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                vars.iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        let stored = || Some("stored-key".to_owned());
        let key = |config: Result<AiSummaryConfig, String>| config.expect("resolves").api_key;

        let named = args(Ollama, Some("MY_KEY"));
        let found = resolve_ai_config_with(&named, env(&[("MY_KEY", " k1 ")]), stored);
        assert_eq!(key(found).as_deref(), Some("k1"));
        let blank = resolve_ai_config_with(&named, env(&[("MY_KEY", "   ")]), stored);
        assert!(
            blank
                .expect_err("a blank variable is unset")
                .contains("MY_KEY")
        );

        let openai = args(Openai, None);
        let from_env = resolve_ai_config_with(&openai, env(&[("OPENAI_API_KEY", " sk ")]), stored);
        assert_eq!(key(from_env).as_deref(), Some("sk"));
        let from_store = resolve_ai_config_with(&openai, env(&[("OPENAI_API_KEY", "  ")]), stored);
        assert_eq!(key(from_store).as_deref(), Some("stored-key"));

        let keyless = resolve_ai_config_with(
            &args(Ollama, None),
            env(&[("OPENAI_API_KEY", "sk")]),
            stored,
        );
        assert_eq!(key(keyless), None);
    }

    #[test]
    fn provider_inference_rejects_openai_lookalike_hosts_and_does_not_auto_attach_key() {
        assert_eq!(
            infer_provider_from_endpoint(Some("https://api.openai.com/v1")),
            AiProvider::OpenAi
        );
        assert_eq!(
            infer_provider_from_endpoint(Some("http://api.openai.com/v1")),
            AiProvider::Custom
        );
        assert_eq!(
            infer_provider_from_endpoint(Some("https://evil.com/api.openai.com/v1")),
            AiProvider::Custom
        );
        assert_eq!(
            infer_provider_from_endpoint(Some("https://api.openai.com.evil.com/v1")),
            AiProvider::Custom
        );
        assert_eq!(
            infer_provider_from_endpoint(Some("http://localhost:11434/v1")),
            AiProvider::Ollama
        );
        assert_eq!(
            infer_provider_from_endpoint(Some("http://127.0.0.1:1234/v1")),
            AiProvider::LmStudio
        );
        assert_eq!(
            infer_provider_from_endpoint(Some("https://evil.com/11434/v1")),
            AiProvider::Custom
        );

        let lookalike = SummarizeArgs {
            channel: Some("#eng".to_owned()),
            thread: None,
            transcript: None,
            catchup: false,
            since: None,
            all_workspaces: false,
            limit: 50,
            provider: None,
            endpoint: Some("https://evil.com/api.openai.com/v1".to_owned()),
            model: Some("custom-model".to_owned()),
            api_key_env: None,
            timeout: 30,
        };
        let cfg = resolve_ai_config(&lookalike).expect("custom endpoint resolves");
        assert_eq!(cfg.provider, AiProvider::Custom);
        assert!(
            cfg.api_key.is_none(),
            "lookalike URL must never auto-attach OPENAI_API_KEY or Keychain key"
        );
    }

    #[tokio::test]
    async fn summarize_in_archive_hits_wiremock_for_thread_channel_and_transcript() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("authorization", "Bearer test-cli-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "test-llm",
                "choices": [{
                    "message": { "role": "assistant", "content": "Decisions: ship local AI summaries." }
                }]
            })))
            .expect(3)
            .mount(&server)
            .await;

        let (ws, archive) = seeded_archive();
        let cfg = AiSummaryConfig {
            provider: AiProvider::Custom,
            base_url: format!("{}/v1", server.uri()),
            model: "test-llm".to_owned(),
            api_key: Some("test-cli-token".to_owned()),
            ..AiSummaryConfig::default()
        };
        let ctx = Ctx::new(true, None);

        // 1. Thread
        let thread_args = SummarizeArgs {
            channel: Some("#engineering".to_owned()),
            thread: Some("1750000001.000100".to_owned()),
            transcript: None,
            catchup: false,
            since: None,
            all_workspaces: false,
            limit: 50,
            provider: None,
            endpoint: None,
            model: None,
            api_key_env: None,
            timeout: 30,
        };
        assert_eq!(
            cmd_summarize_in_archive(&ctx, &ws, Some(&archive), &cfg, &thread_args)
                .await
                .expect("thread"),
            ExitCode::SUCCESS
        );

        // 2. Channel
        let ch_args = SummarizeArgs {
            thread: None,
            ..thread_args
        };
        assert_eq!(
            cmd_summarize_in_archive(&ctx, &ws, Some(&archive), &cfg, &ch_args)
                .await
                .expect("channel"),
            ExitCode::SUCCESS
        );

        // 3. Transcript
        let tr_args = SummarizeArgs {
            channel: None,
            transcript: Some("F99".to_owned()),
            ..ch_args
        };
        assert_eq!(
            cmd_summarize_in_archive(&ctx, &ws, Some(&archive), &cfg, &tr_args)
                .await
                .expect("transcript"),
            ExitCode::SUCCESS
        );
    }

    #[tokio::test]
    async fn summarize_catchup_briefing_hits_wiremock() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "model": "llama3.2",
                "choices": [{
                    "message": { "role": "assistant", "content": "Needs Your Attention: check #engineering." }
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let (ws, archive) = seeded_archive();
        let briefing = slackless_core::catchup::build_workspace_catchup(
            archive.store(),
            &ws,
            None,
            None,
            slackless_core::catchup::CatchUpWindow::Custom { since_secs: 1 },
            1_760_000_000,
            25,
        )
        .expect("catchup briefing");
        assert!(!briefing.is_empty());

        let cfg = AiSummaryConfig {
            provider: AiProvider::Ollama,
            base_url: format!("{}/v1", server.uri()),
            model: "llama3.2".to_owned(),
            api_key: None,
            ..AiSummaryConfig::default()
        };
        let ctx = Ctx::new(true, None);
        assert_eq!(
            run_summarize_target(&ctx, &cfg, SummaryTarget::CatchUp { briefing })
                .await
                .expect("catchup summary"),
            ExitCode::SUCCESS
        );
    }
}
