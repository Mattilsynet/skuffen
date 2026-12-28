//! Enkle, synkrone smoke-tester mot en deployed Skuffen (typisk dev).
//!
//! Alle tester er `#[ignore]` slik at vanlig `cargo test` aldri treffer et
//! eksternt miljø. Kjør med:
//!
//! ```text
//! cargo test -p skuffen-integration-tests --test deployed_smoke -- --ignored --nocapture
//! ```
//!
//! Tilkobling følger `skuffen-manual`: `nats context` (navn via
//! `SKUFFEN_E2E_NATS_CONTEXT`, ellers aktiv context), deretter `NATS_URL` og
//! `APP_NATS_CREDENTIALS`, deretter `nats://127.0.0.1:4222`.
//! `SIKRI_SAKSBEHANDLER_ID` og `SIKRI_SAKSBEHANDLER_ENHET` er påkrevd.

use std::path::Path;
use std::process::Command as StdCommand;
use std::sync::Once;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use async_nats::{Client, ConnectOptions, jetstream};
use bytes::Bytes;
use futures::StreamExt;
use lib_nats::chunked_upload::{ChunkedUploadClient, ChunkedUploadClientConfig, UploadRequest};
use lib_schemas::skuffen::command::commands::{Command, CommandEnvelope};
use lib_schemas::skuffen::command::journalpost::{
    JournalpostCommon, OpprettInterntNotatJournalpost,
};
use lib_schemas::skuffen::command::sak::{Arkivdel, OpprettSak};
use lib_schemas::skuffen::dokument::{Dokument as DtoDokument, Dokumentform};
use lib_schemas::skuffen::query::queries::{HentSakQuery, SakKey as DtoSakKey};
use lib_schemas::skuffen::sak::{Ordningsverdi, Sakstittel};
use lib_schemas::skuffen::status::{SkuffenCommandEvent, SkuffenCommandStatusV1};
use lib_schemas::skuffen::tilgang::Tilgjengelighet;
use tokio::time::Instant;
use uuid::Uuid;

const DEFAULT_NATS_URL: &str = "nats://127.0.0.1:4222";
const RESOURCES_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/resources");
const JOURNALPOST_PDF: &str = "dummy_journal_entry_report.pdf";
const STATUS_TIMEOUT: Duration = Duration::from_secs(60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

struct Target {
    url: String,
    creds: Option<String>,
}

fn non_empty(value: String) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn required_env(name: &str) -> Result<String> {
    std::env::var(name)
        .ok()
        .and_then(non_empty)
        .ok_or_else(|| anyhow!("Environment variable {name} must be set and non-empty"))
}

fn nats_context_target(context_name: Option<&str>) -> Result<Target> {
    let mut command = StdCommand::new("nats");
    command.args(["context", "info", "--json"]);
    if let Some(name) = context_name {
        command.arg(name);
    }
    let output = command.output()?;
    if !output.status.success() {
        bail!("nats context info failed");
    }
    let json: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let field = |name: &str| {
        json.get(name)
            .and_then(|value| value.as_str())
            .and_then(|value| non_empty(value.to_string()))
    };
    let url = field("url").ok_or_else(|| anyhow!("nats context has no url"))?;
    Ok(Target {
        url,
        creds: field("creds"),
    })
}

fn resolve_target() -> Target {
    dotenvy::dotenv().ok();
    let context = std::env::var("SKUFFEN_E2E_NATS_CONTEXT")
        .ok()
        .and_then(non_empty);
    if let Some(target) = context
        .as_deref()
        .and_then(|name| nats_context_target(Some(name)).ok())
        .or_else(|| nats_context_target(None).ok())
    {
        return target;
    }
    let creds = std::env::var("APP_NATS_CREDENTIALS")
        .ok()
        .and_then(non_empty);
    let url = std::env::var("NATS_URL")
        .ok()
        .and_then(non_empty)
        .unwrap_or_else(|| DEFAULT_NATS_URL.to_string());
    Target { url, creds }
}

fn redact_url_userinfo(url: &str) -> String {
    let authority_start = url.find("://").map_or(0, |scheme_end| scheme_end + 3);
    let authority = &url[authority_start..];
    let authority_end = authority
        .char_indices()
        .find_map(|(index, ch)| matches!(ch, '/' | '?' | '#').then_some(index))
        .unwrap_or(authority.len());
    let Some(at_index) = authority[..authority_end].rfind('@') else {
        return url.to_string();
    };
    format!(
        "{}<redacted>@{}",
        &url[..authority_start],
        &url[authority_start + at_index + 1..]
    )
}

async fn connect() -> Result<Client> {
    static CRYPTO: Once = Once::new();
    CRYPTO.call_once(|| {
        rustls::crypto::aws_lc_rs::default_provider()
            .install_default()
            .ok();
    });

    let target = resolve_target();
    println!(
        "Deployed smoke target: {}",
        redact_url_userinfo(&target.url)
    );
    let mut options = ConnectOptions::new();
    if let Some(creds) = target.creds.as_deref() {
        let creds_path = Path::new(creds);
        if creds_path.exists() {
            options = options.credentials_file(creds_path).await?;
        } else {
            options = options
                .credentials(creds)
                .map_err(|_| anyhow!("invalid APP_NATS_CREDENTIALS inline credentials"))?;
        }
    }
    Ok(options.connect(&target.url).await?)
}

async fn request_json<T: serde::Serialize>(
    client: &Client,
    subject: &str,
    payload: &T,
) -> Result<serde_json::Value> {
    let body = serde_json::to_vec(payload)?;
    let inbox = client.new_inbox();
    let mut sub = client.subscribe(inbox.clone()).await?;
    client
        .publish_with_reply(subject.to_string(), inbox, Bytes::from(body))
        .await?;
    let response = tokio::time::timeout(REQUEST_TIMEOUT, sub.next())
        .await
        .map_err(|_| anyhow!("Timed out waiting for reply on {subject}"))?;
    let response = response.ok_or_else(|| anyhow!("Missing NATS response on {subject}"))?;
    if response.status == Some(async_nats::StatusCode::NO_RESPONDERS) || response.payload.is_empty()
    {
        bail!("No responders for {subject}");
    }
    Ok(serde_json::from_slice(&response.payload)?)
}

async fn send_commands(
    client: &Client,
    commands: &[CommandEnvelope<Command>],
) -> Result<Vec<Uuid>> {
    let expected: Vec<Uuid> = commands.iter().map(|c| c.command_id).collect();
    let response = request_json(client, "arkiv.arkiver", &commands).await?;
    let ok = response
        .get("Ok")
        .ok_or_else(|| anyhow!("Unexpected kvittering from arkiv.arkiver: {response}"))?;
    let command_ids: Vec<Uuid> = serde_json::from_value(ok["command_ids"].clone())?;
    assert_eq!(command_ids, expected, "{response}");
    Ok(command_ids)
}

/// Venter på terminal status for hver kommando, med felles frist. Feiler hvis
/// en kommando ender i noe annet enn `Fullfort`.
async fn wait_terminal_ok(
    client: &Client,
    command_ids: &[Uuid],
    timeout: Duration,
) -> Result<Vec<SkuffenCommandStatusV1>> {
    let stream = jetstream::new(client.clone())
        .get_or_create_stream(jetstream::stream::Config {
            name: "arkiv_status".to_string(),
            subjects: vec!["arkiv.status.>".to_string()],
            max_age: Duration::from_secs(60 * 60 * 24 * 180),
            ..Default::default()
        })
        .await?;
    let deadline = Instant::now() + timeout;
    let mut terminals = Vec::new();

    for command_id in command_ids {
        let consumer = stream
            .create_consumer(jetstream::consumer::pull::Config {
                durable_name: None,
                ack_policy: jetstream::consumer::AckPolicy::Explicit,
                deliver_policy: jetstream::consumer::DeliverPolicy::All,
                filter_subject: format!("arkiv.status.{command_id}.command"),
                ..Default::default()
            })
            .await?;
        let mut messages = consumer.messages().await?;
        let terminal = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = tokio::time::timeout(remaining, messages.next())
                .await
                .map_err(|_| anyhow!("Timed out waiting for terminal status for {command_id}"))?
                .ok_or_else(|| anyhow!("Status consumer closed for {command_id}"))??;
            let event: SkuffenCommandStatusV1 = serde_json::from_slice(&message.payload)?;
            message
                .ack()
                .await
                .map_err(|err| anyhow!(err.to_string()))?;
            println!(
                "  {command_id}: {:?}{} {}",
                event.hendelse,
                if event.terminal { " (terminal)" } else { "" },
                event.message
            );
            if event.terminal {
                if event.hendelse != SkuffenCommandEvent::Fullfort {
                    bail!(
                        "Command {command_id} ended as {:?} ({:?}): {}",
                        event.hendelse,
                        event.error_code,
                        event.message
                    );
                }
                break event;
            }
        };
        terminals.push(terminal);
    }
    Ok(terminals)
}

async fn upload_pdf(client: &Client, dokument_referanse: Uuid) -> Result<()> {
    let path = Path::new(RESOURCES_DIR).join(JOURNALPOST_PDF);
    let bytes = std::fs::read(&path)
        .map_err(|err| anyhow!("Missing resource file {}: {err}", path.display()))?;
    let uploader = ChunkedUploadClient::new(
        client.clone(),
        ChunkedUploadClientConfig {
            base_subject: "arkiv.arkiver.media".to_string(),
            ..ChunkedUploadClientConfig::default()
        },
    );
    uploader
        .upload(UploadRequest {
            upload_id: dokument_referanse.to_string(),
            bytes: Bytes::from(bytes),
            filename: Some(JOURNALPOST_PDF.to_string()),
            content_type: Some("application/pdf".to_string()),
        })
        .await?;
    Ok(())
}

fn opprett_sak(
    client_reference: Uuid,
    saksbehandler_id: &str,
    saksbehandler_enhet: &str,
) -> Result<CommandEnvelope<Command>> {
    Ok(CommandEnvelope {
        command_id: Uuid::new_v4(),
        correlation_id: None,
        payload: Command::OpprettSak(OpprettSak {
            kildesystem: None,
            client_reference,
            sakstittel: Sakstittel::try_from(format!("Skuffen smoke test {}", Uuid::new_v4()))?,
            arkivdel: Arkivdel::Tilsynsdivisjonene,
            saksbehandler_id: Some(saksbehandler_id.to_string()),
            saksbehandler_enhet: Some(saksbehandler_enhet.to_string()),
            ordningsverdi: Ordningsverdi::new("123".to_string())?,
            tilgjengelighet: Tilgjengelighet::Offentlig,
        }),
    })
}

async fn hent_sak(client: &Client, client_reference: Uuid) -> Result<serde_json::Value> {
    let query = HentSakQuery {
        key: DtoSakKey::ClientReference(client_reference),
    };
    request_json(client, "arkiv.request.sak.hent", &query).await
}

#[tokio::test]
#[ignore = "kjører mot deployed miljø; bruk --ignored"]
async fn ready() -> Result<()> {
    let client = connect().await?;
    let response = request_json(&client, "skuffen.ready", &"ping").await?;
    assert_eq!(
        response.get("status").and_then(|s| s.as_str()),
        Some("Ok"),
        "{response}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "kjører mot deployed miljø; bruk --ignored"]
async fn opprett_sak_fullfores_og_kan_leses() -> Result<()> {
    let saksbehandler_id = required_env("SIKRI_SAKSBEHANDLER_ID")?;
    let saksbehandler_enhet = required_env("SIKRI_SAKSBEHANDLER_ENHET")?;
    let client = connect().await?;

    let sak_client_reference = Uuid::new_v4();
    let command = opprett_sak(
        sak_client_reference,
        &saksbehandler_id,
        &saksbehandler_enhet,
    )?;
    let command_ids = send_commands(&client, &[command]).await?;

    let terminals = wait_terminal_ok(&client, &command_ids, STATUS_TIMEOUT).await?;
    let saksnummer = terminals[0]
        .saksnummer
        .as_ref()
        .expect("OpprettSak skal gi saksnummer")
        .as_str()
        .to_string();
    println!("saksnummer={saksnummer}");

    let response = hent_sak(&client, sak_client_reference).await?;
    assert_eq!(
        response.get("status").and_then(|s| s.as_str()),
        Some("Ok"),
        "{response}"
    );
    assert_eq!(
        response
            .pointer("/payload/saksnummer")
            .and_then(|s| s.as_str()),
        Some(saksnummer.as_str()),
        "{response}"
    );
    assert!(
        response
            .pointer("/payload/arkiv_sak_id")
            .and_then(|s| s.as_str())
            .is_some_and(|id| !id.is_empty()),
        "{response}"
    );

    let ukjent = hent_sak(&client, Uuid::new_v4()).await?;
    assert_eq!(ukjent.get("status").and_then(|s| s.as_str()), Some("Error"));
    Ok(())
}

#[tokio::test]
#[ignore = "kjører mot deployed miljø; bruk --ignored"]
async fn journalpost_med_bytes_dokument_fullfores() -> Result<()> {
    let saksbehandler_id = required_env("SIKRI_SAKSBEHANDLER_ID")?;
    let saksbehandler_enhet = required_env("SIKRI_SAKSBEHANDLER_ENHET")?;
    let client = connect().await?;

    let sak_client_reference = Uuid::new_v4();
    let dokument_client_reference = Uuid::new_v4();
    let dokument_referanse = Uuid::new_v4();
    upload_pdf(&client, dokument_referanse).await?;

    let opprett_sak = opprett_sak(
        sak_client_reference,
        &saksbehandler_id,
        &saksbehandler_enhet,
    )?;
    let journalpost = CommandEnvelope {
        command_id: Uuid::new_v4(),
        correlation_id: None,
        payload: Command::OpprettInterntNotatJournalpost(OpprettInterntNotatJournalpost {
            felles: JournalpostCommon {
                client_reference: Uuid::new_v4(),
                tittel: format!("Skuffen smoke internt notat {}", Uuid::new_v4()),
                dokument_dato: "2025-01-01".to_string(),
                saksbehandler: saksbehandler_id.clone(),
                saksbehandler_enhet: saksbehandler_enhet.clone(),
                tilgjengelighet: Tilgjengelighet::Offentlig,
                dokumenter: vec![DtoDokument {
                    client_reference: dokument_client_reference,
                    tittel: "Skuffen smoke dokument".to_string(),
                    form: Dokumentform::Bytes {
                        filtype: "PDF".to_string(),
                        dokument_referanse,
                    },
                }],
                sak_key: DtoSakKey::ClientReference(sak_client_reference),
                kildesystem: None,
            },
        }),
    };
    let journalpost_command_id = journalpost.command_id;

    let command_ids = send_commands(&client, &[opprett_sak, journalpost]).await?;
    let terminals = wait_terminal_ok(&client, &command_ids, STATUS_TIMEOUT).await?;

    assert!(
        terminals[0].saksnummer.is_some(),
        "OpprettSak uten saksnummer"
    );
    let journalpost_event = &terminals[1];
    assert_eq!(journalpost_event.command_id, journalpost_command_id);
    assert!(
        journalpost_event.journalpost_id.is_some(),
        "Journalpostkommandoen mangler journalpost_id: {journalpost_event:?}"
    );
    assert!(
        journalpost_event
            .dokument_client_references
            .as_ref()
            .is_some_and(|docs| docs.contains(&dokument_client_reference)),
        "Dokumentreferansen mangler i status: {journalpost_event:?}"
    );
    Ok(())
}
