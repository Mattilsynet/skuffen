use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use domain::eksekvering::id::{SkuffenDokumentId, SkuffenJournalpostId};
use domain::eksekvering::operasjon::{
    Beslutning, EntitetId, Operasjon, Operasjonstype, muterer_arkivet, vurder, vurder_avslutt_sak,
};
use domain::eksekvering::tilstand::{JournalpostTilstand, SakMedBarn};
use domain::eksekvering::typer::{
    CommandEvent, CommandStatus, EksekveringFeil, Operasjonshendelse, Operasjonstatus,
    StatusErrorCode,
};

use crate::command::ports::operasjon_port::CommandMetadata;

use crate::command::materialisering::Dokumentkilde;
use crate::command::ports::{
    eksekvering_port::{ArkivGateway, Journalstatus, ObservertJournalstatus},
    fakta_port::FaktaRepository,
    operasjon_port::{CommandOutcome, Faktaoppdatering, OperasjonRepository},
    status_publisher_port::StatusPublisher,
};

enum Utfall {
    Ferdig(Faktaoppdatering),
    /// Skriv observerte fakta og prøv igjen senere.
    PollIgjen {
        oppdatering: Faktaoppdatering,
    },
}

const DOGN: Duration = Duration::from_secs(24 * 60 * 60);

/// RPA journalfører innen timen. Står journalposten fortsatt uten `J` etter et
/// døgn med polling, venter den på noe utenfor arkivets normale løp, og da
/// gir det ingenting å spørre oftere enn én gang i døgnet.
pub(crate) fn neste_poll_om(poll_intervall: Duration, attempt_no: i32) -> Duration {
    let forsok_forste_dogn = DOGN.as_millis() / poll_intervall.as_millis().max(1);
    if u128::try_from(attempt_no).unwrap_or(0) < forsok_forste_dogn {
        poll_intervall
    } else {
        DOGN
    }
}

/// Skriveoperasjoner går i to faser (SKU-0016 R4): `klar → sendt` commites før
/// arkivkallet, og `sendt → ok` med arkivsvar og faktaoppdatering i én
/// transaksjon etterpå. Der ligger at-most-once-grensen — en DB-feil etter et
/// vellykket arkivskriv gir `krever_avklaring`, ikke et duplikat.
pub struct EksekverOperasjonService {
    operasjon_repo: Box<dyn OperasjonRepository>,
    fakta_repo: Box<dyn FaktaRepository>,
    gateway: Box<dyn ArkivGateway>,
    render: Box<dyn RenderOperasjon>,
    publisher: Box<dyn StatusPublisher>,
    executor_id: String,
    poll_intervall: Duration,
}

/// Egen seam fordi rendring går mot object store, ikke mot arkivet.
#[async_trait::async_trait]
pub trait RenderOperasjon: Send + Sync {
    async fn render(
        &self,
        dokument_id: SkuffenDokumentId,
        mal_referanse: uuid::Uuid,
        felter: &[domain::eksekvering::html_template::TemplateFelt],
        saksnummer: Option<&str>,
    ) -> Result<uuid::Uuid, EksekveringFeil>;
}

impl EksekverOperasjonService {
    pub fn new(
        operasjon_repo: Box<dyn OperasjonRepository>,
        fakta_repo: Box<dyn FaktaRepository>,
        gateway: Box<dyn ArkivGateway>,
        render: Box<dyn RenderOperasjon>,
        publisher: Box<dyn StatusPublisher>,
        executor_id: impl Into<String>,
        poll_intervall: Duration,
    ) -> Self {
        Self {
            operasjon_repo,
            fakta_repo,
            gateway,
            render,
            publisher,
            executor_id: executor_id.into(),
            poll_intervall,
        }
    }

    /// Kjører neste kjørbare operasjon. `Ok(false)` betyr at køen er tom.
    pub async fn run_next(&self) -> Result<bool> {
        let Some(op) = self.operasjon_repo.hent_neste_kjorbare().await? else {
            return Ok(false);
        };
        self.execute(op).await?;
        Ok(true)
    }

    /// Eksekveringen starter fra et databaseoppslag, ikke fra en melding, så
    /// det finnes ingen innkommende trace å henge seg på. Forsøket får sin
    /// egen, merket med id-ene som knytter den til forespørselen.
    #[tracing::instrument(
        skip_all,
        name = "operasjon.utfor",
        fields(
            command_id = tracing::field::Empty,
            correlation_id = tracing::field::Empty,
            operasjon_id = %op.operasjon_id.0,
            operasjonstype = op.operasjonstype.as_code(),
            attempt_no = tracing::field::Empty,
        )
    )]
    pub async fn execute(&self, op: Operasjon) -> Result<()> {
        // Kun til spanet. Publiseringen leser sin egen kopi etterpå, fordi
        // kontekst endrer seg mens operasjonen kjører.
        let command = self
            .operasjon_repo
            .hent_command_metadata(op.operasjon_id)
            .await?;

        let span = tracing::Span::current();
        span.record("command_id", tracing::field::display(command.command_id));
        if let Some(correlation_id) = command.correlation_id {
            span.record("correlation_id", tracing::field::display(correlation_id));
        }

        // Asserterer en databaseinvariant, ikke en tilstand som kan oppstå:
        // `operasjon.sak_id` peker på `sak_tilstand(sak_id)` uten CASCADE, og
        // `sak_tilstand.sak_id` på `entitet(skuffen_id)`. Finnes operasjonen,
        // må begge radene finnes. `None` betyr at noen har droppet
        // fremmednøklene manuelt.
        let facts = self
            .fakta_repo
            .hent_sak_med_barn(op.sak_id)
            .await?
            .ok_or_else(|| anyhow!("sak facts missing for operasjon"))?;

        match self.beslutt(&op, &facts).await? {
            Beslutning::Blokkert(grunn) => {
                // Blokkeringsårsak er spørrbar tilstand (D33) i
                // `siste_detalj`, så vi publiserer ikke ved
                // `blokkert ↔ klar`-flakking. Debug fordi en blokkert
                // operasjon vurderes hvert 30. sekund (SKU-0020 R3).
                tracing::debug!(
                    grunn = grunn.safe_detail(),
                    "operasjon blokkert: {}",
                    op.operasjonstype.as_code()
                );
                self.operasjon_repo
                    .marker_blokkert(op.operasjon_id, None, &grunn.safe_detail())
                    .await?;
            }
            Beslutning::AlleredeUtfort => {
                tracing::info!("operasjon allerede utført: {}", op.operasjonstype.as_code());
                self.operasjon_repo
                    .fullfor_ok(op.operasjon_id, 0, Faktaoppdatering::Ingen)
                    .await?;
                self.publiser(&op, Operasjonshendelse::Ok, 0, "Allerede utført.", None)
                    .await?;
            }
            Beslutning::Ugyldig(brudd) => {
                tracing::warn!(
                    brudd = brudd.safe_detail(),
                    "operasjon er ugyldig: {}",
                    op.operasjonstype.as_code()
                );
                self.operasjon_repo
                    .marker_feilet(op.operasjon_id, 0, &brudd.safe_detail())
                    .await?;
                self.publiser(
                    &op,
                    Operasjonshendelse::Feilet,
                    0,
                    "Operasjonen kan ikke utføres.",
                    Some(StatusErrorCode::ProcessingFailed),
                )
                .await?;
            }
            Beslutning::Utfor => self.utfor(&op, &facts).await?,
        }

        Ok(())
    }

    async fn beslutt(&self, op: &Operasjon, facts: &SakMedBarn) -> Result<Beslutning> {
        if op.operasjonstype == Operasjonstype::AvsluttSak {
            // Eneste unntak fra facts-only-regelen (D4): den trenger å vite at
            // alle andre operasjoner på saken er terminalt ok.
            let sosken = self
                .operasjon_repo
                .hent_sammendrag_for_sak(op.sak_id)
                .await?;
            let udekomponerte = self
                .operasjon_repo
                .hent_udekomponerte_kommandoer(op.sak_id)
                .await?;
            if !udekomponerte.is_empty() {
                tracing::debug!(
                    udekomponerte_command_ids = ?udekomponerte,
                    "avslutning venter på kommandoer uten operasjoner"
                );
            }
            Ok(vurder_avslutt_sak(op, facts, &sosken, &udekomponerte))
        } else {
            Ok(vurder(op, facts))
        }
    }

    async fn utfor(&self, op: &Operasjon, facts: &SakMedBarn) -> Result<()> {
        let attempt_no = self
            .operasjon_repo
            .marker_kjorer(op.operasjon_id, &self.executor_id)
            .await?;
        tracing::Span::current().record("attempt_no", attempt_no);

        // At-most-once-grensen. Idempotente operasjoner hopper over den og kan
        // retryes fritt i stedet for å havne i `krever_avklaring`.
        if muterer_arkivet(op.operasjonstype) {
            self.operasjon_repo
                .marker_sendt(op.operasjon_id, attempt_no)
                .await?;
        }

        match self.arkivkall(op, facts).await {
            Ok(Utfall::Ferdig(oppdatering)) => {
                self.operasjon_repo
                    .fullfor_ok(op.operasjon_id, attempt_no, oppdatering)
                    .await
                    .context("failed to commit successful operation")?;
                tracing::info!(
                    attempt_no,
                    "operasjon utført: {} (forsøk {attempt_no})",
                    op.operasjonstype.as_code()
                );
                self.publiser(op, Operasjonshendelse::Ok, attempt_no, "Utført.", None)
                    .await?;
            }
            Ok(Utfall::PollIgjen { oppdatering }) => {
                let om = neste_poll_om(self.poll_intervall, attempt_no);
                let neste = chrono::Utc::now()
                    + chrono::Duration::from_std(om).unwrap_or(chrono::Duration::hours(1));
                // Poller mot RPA og kan vente i timer. Uten denne er ventingen
                // usynlig i loggen.
                tracing::info!(
                    attempt_no,
                    neste_forsok_at = %neste,
                    "operasjon venter, poller igjen: {}",
                    op.operasjonstype.as_code()
                );
                self.operasjon_repo
                    .fullfor_poll(op.operasjon_id, attempt_no, oppdatering, neste)
                    .await?;
            }
            Err(feil) if feil.er_recoverable() => {
                // Retryes for alltid, med backoff opp til én gang per døgn
                // (SKU-0016 R6). Ingen maks antall forsøk.
                let neste = crate::command::services::eksekvering_backoff::neste_backoff(
                    attempt_no.max(1) as u32 - 1,
                );
                tracing::warn!(
                    attempt_no,
                    kode = feil.kode,
                    error_code = feil.error_code.as_code(),
                    neste_forsok_at = %neste,
                    "operasjonsforsøk feilet, nytt forsøk kommer: {} (forsøk {attempt_no})",
                    op.operasjonstype.as_code()
                );
                self.operasjon_repo
                    .marker_retry(op.operasjon_id, attempt_no, &feil.siste_detalj(), neste)
                    .await?;
                self.publiser(
                    op,
                    Operasjonshendelse::ForsokFeilet,
                    attempt_no,
                    &feil.melding,
                    Some(feil.error_code),
                )
                .await?;
            }
            Err(feil) => {
                tracing::error!(
                    attempt_no,
                    kode = feil.kode,
                    error_code = feil.error_code.as_code(),
                    "operasjon feilet terminalt: {} (forsøk {attempt_no})",
                    op.operasjonstype.as_code()
                );
                self.operasjon_repo
                    .marker_feilet(op.operasjon_id, attempt_no, &feil.siste_detalj())
                    .await?;
                self.publiser(
                    op,
                    Operasjonshendelse::Feilet,
                    attempt_no,
                    &feil.melding,
                    Some(feil.error_code),
                )
                .await?;
            }
        }

        Ok(())
    }

    async fn arkivkall(
        &self,
        op: &Operasjon,
        facts: &SakMedBarn,
    ) -> Result<Utfall, EksekveringFeil> {
        match op.operasjonstype {
            Operasjonstype::OpprettSak => self.opprett_sak(op).await,
            Operasjonstype::SettSaksansvarlig => self.sett_saksansvarlig(facts).await,
            Operasjonstype::AvsluttSak => self.avslutt_sak(facts).await,
            Operasjonstype::RenderDokument => self.render_dokument(op, facts).await,
            Operasjonstype::OpprettJournalpost => self.opprett_journalpost(op, facts).await,
            Operasjonstype::LeggTilVedlegg => self.legg_til_vedlegg(op, facts).await,
            Operasjonstype::Journalfor => {
                self.statusovergang(
                    op,
                    facts,
                    Journalstatus::Journalfoert,
                    JournalpostTilstand::Journalfoert,
                )
                .await
            }
            Operasjonstype::SettEkspedert => {
                self.statusovergang(
                    op,
                    facts,
                    Journalstatus::Ekspedert,
                    JournalpostTilstand::Ekspedert,
                )
                .await
            }
            Operasjonstype::KlargjorForEkspedering => {
                self.statusovergang(
                    op,
                    facts,
                    Journalstatus::KlarForEkspedering,
                    JournalpostTilstand::KlarForEkspedering,
                )
                .await
            }
            Operasjonstype::AvventJournalfort => self.avvent_journalfort(op, facts).await,
            Operasjonstype::Avskriv => self.avskriv(op, facts).await,
        }
    }

    // --- sak ---

    async fn opprett_sak(&self, op: &Operasjon) -> Result<Utfall, EksekveringFeil> {
        let attributter = self
            .fakta_repo
            .hent_sak_attributter(op.sak_id)
            .await
            .map_err(|err| {
                EksekveringFeil::intern_midlertidig("intern_sak_attributter_utilgjengelig")
                    .med_intern_detalj(err.to_string())
            })?
            .ok_or_else(|| EksekveringFeil::intern("intern_sak_attributter_mangler"))?;

        let resultat = self.gateway.opprett_sak(&attributter).await?;

        Ok(Utfall::Ferdig(Faktaoppdatering::SakOpprettet {
            arkiv_id: resultat.saksnummer,
        }))
    }

    async fn sett_saksansvarlig(&self, facts: &SakMedBarn) -> Result<Utfall, EksekveringFeil> {
        let saksnummer = krev_arkiv_id(facts.arkiv_id.as_deref(), "intern_sak_arkiv_id_mangler")?;
        let oensket = facts
            .oensket_saksansvarlig
            .as_ref()
            .ok_or_else(|| EksekveringFeil::intern("intern_oensket_saksansvarlig_mangler"))?;

        self.gateway
            .sett_saksansvarlig(
                saksnummer,
                &oensket.saksbehandler_id,
                &oensket.enhet,
                facts.kildesystem.as_deref(),
            )
            .await?;

        Ok(Utfall::Ferdig(Faktaoppdatering::SaksansvarligSatt {
            saksbehandler_id: oensket.saksbehandler_id.clone(),
            saksbehandler_enhet: oensket.enhet.clone(),
        }))
    }

    async fn avslutt_sak(&self, facts: &SakMedBarn) -> Result<Utfall, EksekveringFeil> {
        let saksnummer = krev_arkiv_id(facts.arkiv_id.as_deref(), "intern_sak_arkiv_id_mangler")?;
        self.gateway
            .avslutt_sak(saksnummer, facts.kildesystem.as_deref())
            .await?;
        Ok(Utfall::Ferdig(Faktaoppdatering::SakAvsluttet))
    }

    // --- dokument ---

    async fn render_dokument(
        &self,
        op: &Operasjon,
        facts: &SakMedBarn,
    ) -> Result<Utfall, EksekveringFeil> {
        let dokument_id = krev_dokument(op)?;
        let attributter = self
            .fakta_repo
            .hent_dokument_attributter(dokument_id)
            .await
            .map_err(|err| {
                EksekveringFeil::intern_midlertidig("intern_dokument_attributter_utilgjengelig")
                    .med_intern_detalj(err.to_string())
            })?
            .ok_or_else(|| EksekveringFeil::intern("intern_dokument_attributter_mangler"))?;

        let Dokumentkilde::HtmlTemplate {
            mal_referanse,
            felter,
            rendered_dokument_referanse,
        } = &attributter.kilde
        else {
            return Err(EksekveringFeil::intern("intern_dokument_er_ikke_mal"));
        };

        // Avbrutt forsøk kan ha lagret PDF-en allerede (SKU-0005 R10).
        if let Some(referanse) = rendered_dokument_referanse {
            return Ok(Utfall::Ferdig(Faktaoppdatering::DokumentRendret {
                dokument_id,
                rendered_dokument_referanse: *referanse,
            }));
        }

        let referanse = self
            .render
            .render(
                dokument_id,
                *mal_referanse,
                felter,
                facts.arkiv_id.as_deref(),
            )
            .await?;

        Ok(Utfall::Ferdig(Faktaoppdatering::DokumentRendret {
            dokument_id,
            rendered_dokument_referanse: referanse,
        }))
    }

    async fn legg_til_vedlegg(
        &self,
        op: &Operasjon,
        facts: &SakMedBarn,
    ) -> Result<Utfall, EksekveringFeil> {
        let dokument_id = krev_dokument(op)?;
        let (journalpost, _) = facts
            .dokument(dokument_id)
            .ok_or_else(|| EksekveringFeil::intern("intern_dokument_fakta_mangler"))?;
        let journalpost_arkiv_id = krev_journalpost_arkiv_id(journalpost.arkiv_id.as_deref())?;

        let attributter = self
            .fakta_repo
            .hent_dokument_attributter(dokument_id)
            .await
            .map_err(|err| {
                EksekveringFeil::intern_midlertidig("intern_dokument_attributter_utilgjengelig")
                    .med_intern_detalj(err.to_string())
            })?
            .ok_or_else(|| EksekveringFeil::intern("intern_dokument_attributter_mangler"))?;

        let vedlegg_id = self
            .gateway
            .legg_til_vedlegg(
                journalpost_arkiv_id,
                &attributter,
                journalpost.kildesystem.as_deref(),
            )
            .await?;

        Ok(Utfall::Ferdig(Faktaoppdatering::VedleggArkivert {
            dokument_id,
            arkiv_id: vedlegg_id.map(|id| id.to_string()),
        }))
    }

    // --- journalpost ---

    async fn opprett_journalpost(
        &self,
        op: &Operasjon,
        facts: &SakMedBarn,
    ) -> Result<Utfall, EksekveringFeil> {
        let journalpost_id = krev_journalpost(op)?;
        let saksnummer = krev_arkiv_id(facts.arkiv_id.as_deref(), "intern_sak_arkiv_id_mangler")?;

        let attributter = self
            .fakta_repo
            .hent_journalpost_attributter(journalpost_id)
            .await
            .map_err(|err| {
                EksekveringFeil::intern_midlertidig("intern_journalpost_attributter_utilgjengelig")
                    .med_intern_detalj(err.to_string())
            })?
            .ok_or_else(|| EksekveringFeil::intern("intern_journalpost_attributter_mangler"))?;

        let dokumenter = self
            .fakta_repo
            .hent_dokumenter_for_journalpost(journalpost_id)
            .await
            .map_err(|err| {
                EksekveringFeil::intern_midlertidig("intern_dokumenter_utilgjengelig")
                    .med_intern_detalj(err.to_string())
            })?;
        let (hoveddokument_id, hoveddokument) = dokumenter
            .into_iter()
            .find(|(_, dok)| dok.er_hoveddokument())
            .ok_or_else(|| EksekveringFeil::intern("intern_hoveddokument_mangler"))?;

        let resultat = self
            .gateway
            .opprett_journalpost(saksnummer, &attributter, &hoveddokument)
            .await?;

        Ok(Utfall::Ferdig(Faktaoppdatering::JournalpostOpprettet {
            journalpost_id,
            arkiv_id: resultat.journalpost_id.to_string(),
            hoveddokument_id,
        }))
    }

    async fn statusovergang(
        &self,
        op: &Operasjon,
        facts: &SakMedBarn,
        status: Journalstatus,
        tilstand: JournalpostTilstand,
    ) -> Result<Utfall, EksekveringFeil> {
        let journalpost_id = krev_journalpost(op)?;
        let (arkiv_id, kildesystem) = self.journalpost_arkivdata(facts, journalpost_id)?;

        self.gateway
            .sett_journalpost_status(arkiv_id, status, kildesystem)
            .await?;

        Ok(Utfall::Ferdig(Faktaoppdatering::JournalpostStatus {
            journalpost_id,
            tilstand,
        }))
    }

    async fn avskriv(&self, op: &Operasjon, facts: &SakMedBarn) -> Result<Utfall, EksekveringFeil> {
        let journalpost_id = krev_journalpost(op)?;
        let (arkiv_id, kildesystem) = self.journalpost_arkivdata(facts, journalpost_id)?;
        self.gateway
            .avskriv_journalpost(arkiv_id, kildesystem, None)
            .await?;

        Ok(Utfall::Ferdig(Faktaoppdatering::JournalpostStatus {
            journalpost_id,
            tilstand: JournalpostTilstand::Avskrevet,
        }))
    }

    /// Poller til RPA har satt `J`. Observert `E` skrives som fakta underveis
    /// (D20), slik at faktabildet er sant selv mens vi venter.
    async fn avvent_journalfort(
        &self,
        op: &Operasjon,
        facts: &SakMedBarn,
    ) -> Result<Utfall, EksekveringFeil> {
        let journalpost_id = krev_journalpost(op)?;
        let (arkiv_id, kildesystem) = self.journalpost_arkivdata(facts, journalpost_id)?;

        let observert = self
            .gateway
            .hent_journalstatus(arkiv_id, kildesystem)
            .await?;

        match observert {
            ObservertJournalstatus::Journalfoert => {
                Ok(Utfall::Ferdig(Faktaoppdatering::JournalpostStatus {
                    journalpost_id,
                    tilstand: JournalpostTilstand::Journalfoert,
                }))
            }
            ObservertJournalstatus::Ekspedert => Ok(Utfall::PollIgjen {
                oppdatering: Faktaoppdatering::JournalpostStatus {
                    journalpost_id,
                    tilstand: JournalpostTilstand::Ekspedert,
                },
            }),
            _ => Ok(Utfall::PollIgjen {
                oppdatering: Faktaoppdatering::Ingen,
            }),
        }
    }

    fn journalpost_arkivdata<'a>(
        &self,
        facts: &'a SakMedBarn,
        journalpost_id: SkuffenJournalpostId,
    ) -> Result<(i32, Option<&'a str>), EksekveringFeil> {
        let journalpost = facts
            .journalpost(journalpost_id)
            .ok_or_else(|| EksekveringFeil::intern("intern_journalpost_fakta_mangler"))?;
        let arkiv_id = krev_journalpost_arkiv_id(journalpost.arkiv_id.as_deref())?;
        Ok((arkiv_id, journalpost.kildesystem.as_deref()))
    }

    /// Metadata leses her, ikke gjenbrukes fra før kjøringen. Kontekst er et
    /// øyeblikksbilde av fakta: `saksnummer` finnes ikke før operasjonen som
    /// opprettet saken har committet, så et eldre oppslag ville sendt en tom
    /// kontekst til klienten.
    async fn publiser(
        &self,
        op: &Operasjon,
        hendelse: Operasjonshendelse,
        attempt_no: i32,
        melding: &str,
        error_code: Option<StatusErrorCode>,
    ) -> Result<()> {
        let command = self
            .operasjon_repo
            .hent_command_metadata(op.operasjon_id)
            .await?;

        self.publisher
            .publiser_operasjonstatus(Operasjonstatus::new(
                command.command_id,
                command.correlation_id,
                op.operasjon_id,
                op.operasjonstype,
                hendelse,
                attempt_no,
                melding,
                error_code,
            ))
            .await?;

        if hendelse.er_terminal() {
            self.publiser_command_outcome(&command, hendelse, melding, error_code)
                .await?;
        }

        Ok(())
    }

    /// Terminal feil publiseres umiddelbart, ikke ved quiescence (SKU-0016 R8).
    /// Foldet er monotont i ordinær behandling — når én operasjon har feilet
    /// terminalt kan resultatet ikke gå tilbake til ok — så eventet er sant i
    /// det øyeblikket det sendes. Bare en eksplisitt admin retry kan åpne det
    /// igjen (SKU-0023).
    async fn publiser_command_outcome(
        &self,
        command: &CommandMetadata,
        hendelse: Operasjonshendelse,
        operasjonsmelding: &str,
        operasjonsfeilkode: Option<StatusErrorCode>,
    ) -> Result<()> {
        let utfall = self
            .operasjon_repo
            .hent_command_outcome(command.command_id)
            .await?;

        let (hendelse, melding, error_code) = match utfall {
            CommandOutcome::Uavklart => return Ok(()),
            CommandOutcome::Fullfort => {
                (CommandEvent::Fullfort, "Forespørselen er fullført.", None)
            }
            // Årsaken er den operasjonen som nettopp feilet, ikke en generisk
            // erstatning. Flere feilende søsken gir flere sanne, terminale
            // hendelser, hver med sin egen årsak.
            CommandOutcome::Feilet if hendelse == Operasjonshendelse::Feilet => (
                CommandEvent::Feilet,
                operasjonsmelding,
                operasjonsfeilkode.or(Some(StatusErrorCode::ProcessingFailed)),
            ),
            // Et søskens `ok` skal ikke skyve den presise feilårsaken ut av
            // klientens siste status. Den ble publisert da operasjonen feilet;
            // loggen gjør undertrykkelsen synlig for den som leter etter en
            // kommando uten terminalt event.
            CommandOutcome::Feilet => {
                tracing::debug!(
                    hendelse = hendelse.as_code(),
                    "kommandofeil allerede publisert, undertrykker duplikat"
                );
                return Ok(());
            }
            CommandOutcome::KreverAvklaring => (
                CommandEvent::KreverAvklaring,
                "Utfallet er ukjent og må avklares manuelt.",
                Some(StatusErrorCode::ProcessingFailed),
            ),
        };

        self.publisher
            .publiser_command_status(CommandStatus::new(
                command.command_id,
                command.correlation_id,
                command.command_type,
                hendelse,
                melding,
                error_code,
                command.kontekst.clone(),
            ))
            .await
    }
}

fn krev_journalpost(
    op: &Operasjon,
) -> Result<domain::eksekvering::id::SkuffenJournalpostId, EksekveringFeil> {
    match op.entitet_id {
        EntitetId::Journalpost(id) => Ok(id),
        _ => Err(EksekveringFeil::intern(
            "intern_forventet_journalpost_entitet",
        )),
    }
}

fn krev_dokument(op: &Operasjon) -> Result<SkuffenDokumentId, EksekveringFeil> {
    match op.entitet_id {
        EntitetId::Dokument(id) => Ok(id),
        _ => Err(EksekveringFeil::intern("intern_forventet_dokument_entitet")),
    }
}

fn krev_arkiv_id<'a>(
    arkiv_id: Option<&'a str>,
    kode: &'static str,
) -> Result<&'a str, EksekveringFeil> {
    arkiv_id.ok_or_else(|| EksekveringFeil::intern(kode))
}

fn krev_journalpost_arkiv_id(arkiv_id: Option<&str>) -> Result<i32, EksekveringFeil> {
    krev_arkiv_id(arkiv_id, "intern_journalpost_arkiv_id_mangler")?
        .parse::<i32>()
        .map_err(|_| EksekveringFeil::intern("intern_journalpost_arkiv_id_ikke_numerisk"))
}
