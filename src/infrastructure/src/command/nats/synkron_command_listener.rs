//! Synkron arkivering: `arkiv.arkiver_synkront` svarer med arkivutfallet i
//! samme request-reply, uten å gå via dekomponering/eksekvering i Postgres
//! (se `application::command::services::synkron_arkivering`).

use crate::command::media::MediaStore;
use crate::command::nats::kvittering;
use crate::command::nats::media_validering::validate_media;
use crate::command::nats::synkron_kvittering::{
    SynkronArkiveringKvittering, fra_kommandoresultater,
};
use crate::command::wire_mapper::map_wire_envelope;
use crate::http::helse::Helse;
use crate::nats::client::NatsClient;
use crate::nats::supervisor::{RESTARTBUDSJETT, TaskSupervisor, tasknavn};
use application::command::services::synkron_arkivering::SynkronArkiveringService;
use async_nats::Message;
use futures::StreamExt;
use lib_schemas::skuffen::command::commands::{Command, CommandSequence};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, Span, error, info};

pub struct SynkronCommandListener {
    client: NatsClient,
    service: SynkronArkiveringService,
    media_store: std::sync::Arc<dyn MediaStore>,
    helse: Helse,
    shutdown: CancellationToken,
}

impl SynkronCommandListener {
    pub fn new(
        client: NatsClient,
        service: SynkronArkiveringService,
        media_store: std::sync::Arc<dyn MediaStore>,
        helse: Helse,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            client,
            service,
            media_store,
            helse,
            shutdown,
        }
    }

    #[tracing::instrument(skip_all, name = "nats.synkron_command_listener")]
    pub async fn run(&self) -> anyhow::Result<()> {
        TaskSupervisor::critical(tasknavn::SYNKRON_COMMAND_LISTENER, RESTARTBUDSJETT)
            .with_shutdown(self.shutdown.clone())
            .with_helse(&self.helse)
            .run(|| self.run_once())
            .await
    }

    async fn run_once(&self) -> anyhow::Result<()> {
        let subject = "arkiv.arkiver_synkront";
        info!("Listening for synchronous command batches on '{}'", subject);

        let mut sub = self
            .client
            .inner()
            .queue_subscribe(
                subject.to_string(),
                "skuffen-synkron-command-processor".to_string(),
            )
            .await?;

        while let Some(msg) = sub.next().await {
            self.process_message(msg).await;
        }

        Err(anyhow::anyhow!(
            "synkron command listener subscription ended unexpectedly"
        ))
    }

    /// Se `CommandListener::process_message`: spanet lages her, og aktiveres
    /// med parent før noe annet henger seg på det.
    async fn process_message(&self, msg: Message) {
        let span = tracing::info_span!(
            "nats.synkron_command_batch",
            subject = %msg.subject,
            reply_subject = ?msg.reply,
            command_count = tracing::field::Empty,
            command_ids = tracing::field::Empty,
        );
        crate::telemetry::set_parent_on_span_from_nats_headers(&span, msg.headers.as_ref());
        self.handle_message(msg).instrument(span).await
    }

    async fn handle_message(&self, msg: Message) {
        info!("mottok synkron kommandobatch");

        let Some(reply_subject) = msg.reply.clone() else {
            error!("Synkron command batch has no reply subject. Ignoring.");
            return;
        };

        let kvittering = self.arkiver_synkront(&msg.payload).await;
        let payload = serde_json::to_vec(&kvittering).unwrap_or_default();
        let _ = self
            .client
            .inner()
            .publish(reply_subject, payload.into())
            .await;
    }

    async fn arkiver_synkront(&self, payload: &[u8]) -> SynkronArkiveringKvittering {
        let avvist = |message: String| SynkronArkiveringKvittering::Error {
            message,
            feilet_command_id: None,
            resultater: Vec::new(),
        };

        let commands: Vec<lib_schemas::skuffen::command::commands::CommandEnvelope<Command>> =
            match serde_json::from_slice(payload) {
                Ok(commands) => commands,
                Err(e) => {
                    error!(
                        error_type = "deserialization",
                        payload_size = payload.len(),
                        "Failed to deserialize synkrone commands: {e}"
                    );
                    return avvist(kvittering::ugyldig_payload(&e));
                }
            };

        let navn: Vec<&'static str> = commands
            .iter()
            .map(|envelope| kvittering::kommandonavn(&envelope.payload))
            .collect();
        let command_ids: Vec<uuid::Uuid> = commands
            .iter()
            .map(|envelope| envelope.command_id)
            .collect();

        match validate_media(self.media_store.as_ref(), &commands).await {
            Ok(feil) if feil.is_empty() => {}
            Ok(feil) => {
                error!(antall_feil = feil.len(), "Media validation failed");
                return avvist(kvittering::manglende_media(&feil, &navn));
            }
            Err(err) => {
                error!(error = %format!("{err:#}"), "media lookup failed");
                return avvist(kvittering::INTERN_FEIL.to_string());
            }
        }

        let command_count = commands.len();
        let sequence = match CommandSequence::try_from(commands) {
            Ok(seq) => seq,
            Err(e) => {
                error!("Invalid synkron command sequence: {e}");
                return avvist(kvittering::TOM_BATCH.to_string());
            }
        };

        Span::current().record("command_count", tracing::field::display(command_count));

        let commands: Vec<_> = sequence.into_iter().map(map_wire_envelope).collect();

        match self.service.handle(commands).await {
            Ok(resultater) => {
                let utforte_ider: Vec<uuid::Uuid> =
                    resultater.iter().map(|r| r.command_id).collect();
                Span::current().record("command_ids", tracing::field::debug(&utforte_ider));
                info!(
                    command_count,
                    "synkron kommandobatch arkivert: {command_count} kommandoer"
                );
                SynkronArkiveringKvittering::Ok {
                    resultater: fra_kommandoresultater(resultater),
                }
            }
            Err((utforte, feil)) => {
                error!(
                    utforte_antall = utforte.len(),
                    posisjon = feil.posisjon,
                    arsak = %feil.melding,
                    "synkron kommandobatch stoppet"
                );
                let feilet_command_id = command_ids.get(feil.posisjon).copied();
                SynkronArkiveringKvittering::Error {
                    message: synkron_feilmelding(&feil.posisjon, &feil.melding, &navn),
                    feilet_command_id,
                    resultater: fra_kommandoresultater(utforte),
                }
            }
        }
    }
}

fn synkron_feilmelding(posisjon: &usize, melding: &str, navn: &[&str]) -> String {
    let kommandonavn = navn.get(*posisjon).copied().unwrap_or("ukjent kommando");
    format!(
        "Batchen stoppet ved kommando {} ({kommandonavn}): {melding}",
        posisjon + 1
    )
}
