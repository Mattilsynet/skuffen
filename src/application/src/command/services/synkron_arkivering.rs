//! Synkron arkivering: svarer med arkivutfallet i samme request-reply, uten
//! å gå via `command_execution`/`operasjon`-tabellene (SKU-0016).
//!
//! Svaret er saksnummer/journalpost-id fra arkivet for hver kommando
//! (`Kommandoresultat`), ikke bare command_id-er, slik at klienten slipper å
//! slå dem opp andre steder.
//!
//! Dette er et bevisst trangere løp enn `arkiv.arkiver`:
//!
//! - Ingen tilstand materialiseres i Postgres. En sak opprettet tidligere i
//!   samme batch kan refereres med `SakKey::ClientReference`; alt annet må
//!   refereres med sakens `arkivId` eller finnes i den samme batchen.
//! - Utgående journalposter avvises. De venter på at RPA setter `J` via
//!   `AvventJournalfort`, en ventetid uten øvre grense som ikke er forenlig
//!   med at kallet skal svare med en gang.
//! - Feiler kommando nummer N, er kommando 1..N-1 allerede arkivert i Sikri.
//!   Det rulles ikke tilbake; svaret lister command_id-ene som ble utført før
//!   feilen, slik at klienten vet hva som står igjen.
use std::collections::HashMap;

use domain::eksekvering::id::SkuffenDokumentId;
use domain::eksekvering::tilstand::JournalpostType;
use uuid::Uuid;

use crate::command::materialisering::{
    DokumentAttributter, Dokumentkilde, JournalpostAttributter, SakAttributter,
};
use crate::command::ports::eksekvering_port::{ArkivGateway, Journalstatus};
use crate::command::services::dekomponer_command::{korrespondanseparter, tilgang};
use crate::command::services::eksekver_operasjon::RenderOperasjon;
use crate::command::{
    Command, CommandEnvelope, Dokument, Dokumentform, OpprettJournalpostCommand, OpprettSakCommand,
    SakKey,
};

/// Feilen fra ett kommandoforsøk i en synkron batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SynkronFeil {
    /// 0-basert plass i den innsendte batchen.
    pub posisjon: usize,
    pub melding: String,
}

/// Hva arkivet faktisk svarte for én kommando. `client_reference` er med der
/// klienten selv satte den, slik at svaret kan knyttes til riktig sak/post
/// uten et eget oppslag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SynkronUtfall {
    SakOpprettet {
        client_reference: Uuid,
        saksnummer: String,
    },
    JournalpostOpprettet {
        client_reference: Uuid,
        saksnummer: String,
        journalpost_id: i32,
    },
    SakAvsluttet {
        saksnummer: String,
    },
    SaksansvarligSatt {
        saksnummer: String,
    },
}

/// Resultatet av én kommando i batchen, i innsendt rekkefølge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kommandoresultat {
    pub command_id: Uuid,
    pub utfall: SynkronUtfall,
}

/// Saken slik den er kjent innenfor denne ene synkrone forespørselen.
#[derive(Debug, Clone)]
struct SakReferanse {
    saksnummer: String,
    kildesystem: Option<String>,
}

pub struct SynkronArkiveringService {
    gateway: Box<dyn ArkivGateway>,
    render: Box<dyn RenderOperasjon>,
}

impl SynkronArkiveringService {
    pub fn new(gateway: Box<dyn ArkivGateway>, render: Box<dyn RenderOperasjon>) -> Self {
        Self { gateway, render }
    }

    /// Kjører kommandoene i innsendt rekkefølge og stopper ved første feil.
    ///
    /// `Ok` bærer resultatet for hver kommando, i rekkefølge, alle arkivert.
    /// `Err` bærer resultatene for kommandoene som ble arkivert før feilen
    /// (kan være tom), og feilen selv.
    pub async fn handle(
        &self,
        commands: Vec<CommandEnvelope<Command>>,
    ) -> Result<Vec<Kommandoresultat>, (Vec<Kommandoresultat>, SynkronFeil)> {
        let mut saker: HashMap<Uuid, SakReferanse> = HashMap::new();
        let mut utforte = Vec::with_capacity(commands.len());

        for (posisjon, envelope) in commands.into_iter().enumerate() {
            match self.utfor(&envelope.payload, &mut saker).await {
                Ok(utfall) => utforte.push(Kommandoresultat {
                    command_id: envelope.command_id,
                    utfall,
                }),
                Err(melding) => return Err((utforte, SynkronFeil { posisjon, melding })),
            }
        }

        Ok(utforte)
    }

    async fn utfor(
        &self,
        command: &Command,
        saker: &mut HashMap<Uuid, SakReferanse>,
    ) -> Result<SynkronUtfall, String> {
        match command {
            Command::OpprettSak(c) => self.opprett_sak(c, saker).await,
            Command::AvsluttSak(c) => {
                let sak = self.sak_referanse(&c.sak_key, saker)?;
                self.gateway
                    .avslutt_sak(&sak.saksnummer, sak.kildesystem.as_deref())
                    .await
                    .map(|()| SynkronUtfall::SakAvsluttet {
                        saksnummer: sak.saksnummer.clone(),
                    })
                    .map_err(|feil| feil.melding)
            }
            Command::SettSaksansvarlig(c) => {
                let sak = self.sak_referanse(&c.sak_key, saker)?;
                self.gateway
                    .sett_saksansvarlig(
                        &sak.saksnummer,
                        &c.saksbehandler_id,
                        &c.saksbehandler_enhet,
                        sak.kildesystem.as_deref(),
                    )
                    .await
                    .map(|()| SynkronUtfall::SaksansvarligSatt {
                        saksnummer: sak.saksnummer.clone(),
                    })
                    .map_err(|feil| feil.melding)
            }
            Command::OpprettInngaaendeJournalpost(c) => {
                self.opprett_journalpost(c, JournalpostType::Inngaende, saker)
                    .await
            }
            Command::OpprettInterntNotatJournalpost(c) => {
                self.opprett_journalpost(c, JournalpostType::InterntNotat, saker)
                    .await
            }
            Command::OpprettUtgaaendeJournalpost(_) => Err(
                "Utgående journalposter venter på at RPA setter journalstatus (J), en ventetid \
                 uten øvre grense. Det er ikke forenlig med synkron arkivering. Bruk \
                 arkiv.arkiver for utgående journalposter."
                    .to_string(),
            ),
        }
    }

    async fn opprett_sak(
        &self,
        command: &OpprettSakCommand,
        saker: &mut HashMap<Uuid, SakReferanse>,
    ) -> Result<SynkronUtfall, String> {
        let attributter = SakAttributter {
            sakstittel: command.sakstittel.clone(),
            arkivdel: command.arkivdel,
            ordningsverdi: command.ordningsverdi.get().to_string(),
            saksbehandler_id: command.saksbehandler_id.clone(),
            saksbehandler_enhet: command.saksbehandler_enhet.clone(),
            tilgang: tilgang(&command.tilgjengelighet),
            kildesystem: command.kildesystem.clone(),
        };

        let resultat = self
            .gateway
            .opprett_sak(&attributter)
            .await
            .map_err(|feil| feil.melding)?;

        saker.insert(
            command.client_reference,
            SakReferanse {
                saksnummer: resultat.saksnummer.clone(),
                kildesystem: command.kildesystem.clone(),
            },
        );
        Ok(SynkronUtfall::SakOpprettet {
            client_reference: command.client_reference,
            saksnummer: resultat.saksnummer,
        })
    }

    async fn opprett_journalpost(
        &self,
        command: &OpprettJournalpostCommand,
        journalposttype: JournalpostType,
        saker: &HashMap<Uuid, SakReferanse>,
    ) -> Result<SynkronUtfall, String> {
        let felles = command.felles();
        let sak = self.sak_referanse(&felles.sak_key, saker)?;

        let mut dokumenter = Vec::with_capacity(felles.dokumenter.len());
        for (indeks, dokument) in felles.dokumenter.iter().enumerate() {
            let rekkefolge = u16::try_from(indeks)
                .map_err(|_| "Journalposten har for mange dokumenter.".to_string())?;
            let kilde = self.dokument_kilde(dokument, &sak.saksnummer).await?;
            dokumenter.push(DokumentAttributter {
                tittel: dokument.tittel.clone(),
                rekkefolge,
                kilde,
            });
        }
        let Some((hoveddokument, vedlegg)) = dokumenter.split_first() else {
            return Err("Journalposten mangler hoveddokument.".to_string());
        };

        let journalpost_attributter = JournalpostAttributter {
            client_reference: felles.client_reference,
            tittel: felles.tittel.clone(),
            dokument_dato: felles.dokument_dato.clone(),
            journalposttype,
            med_utsending: command.med_utsending(),
            saksbehandler_id: felles.saksbehandler.clone(),
            saksbehandler_enhet: felles.saksbehandler_enhet.clone(),
            tilgang: tilgang(&felles.tilgjengelighet),
            korrespondanseparter: korrespondanseparter(command),
            kildesystem: felles.kildesystem.clone(),
        };

        let resultat = self
            .gateway
            .opprett_journalpost(&sak.saksnummer, &journalpost_attributter, hoveddokument)
            .await
            .map_err(|feil| feil.melding)?;

        for vedlegg in vedlegg {
            self.gateway
                .legg_til_vedlegg(
                    resultat.journalpost_id,
                    vedlegg,
                    felles.kildesystem.as_deref(),
                )
                .await
                .map_err(|feil| feil.melding)?;
        }

        // Inngående og internt notat journalføres med en gang: ingen RPA i
        // løpet (SKU-0016 R10). Avskrivning er kun inngående (D21).
        self.gateway
            .sett_journalpost_status(
                resultat.journalpost_id,
                Journalstatus::Journalfoert,
                felles.kildesystem.as_deref(),
            )
            .await
            .map_err(|feil| feil.melding)?;

        if journalposttype == JournalpostType::Inngaende {
            self.gateway
                .avskriv_journalpost(resultat.journalpost_id, felles.kildesystem.as_deref(), None)
                .await
                .map_err(|feil| feil.melding)?;
        }

        Ok(SynkronUtfall::JournalpostOpprettet {
            client_reference: felles.client_reference,
            saksnummer: sak.saksnummer.clone(),
            journalpost_id: resultat.journalpost_id,
        })
    }

    async fn dokument_kilde(
        &self,
        dokument: &Dokument,
        saksnummer: &str,
    ) -> Result<Dokumentkilde, String> {
        match &dokument.form {
            Dokumentform::Bytes {
                dokument_referanse,
                filtype,
            } => Ok(Dokumentkilde::Bytes {
                dokument_referanse: *dokument_referanse,
                filtype: filtype.clone(),
            }),
            Dokumentform::HtmlTemplate {
                mal_referanse,
                felter,
            } => {
                // Ingen lagret dokument_id å gjenbruke; synkron arkivering
                // minter en fersk id for denne ene renderingen.
                let dokument_id = SkuffenDokumentId::from(Uuid::now_v7());
                let referanse = self
                    .render
                    .render(dokument_id, *mal_referanse, felter, Some(saksnummer))
                    .await
                    .map_err(|feil| feil.melding)?;
                Ok(Dokumentkilde::HtmlTemplate {
                    mal_referanse: *mal_referanse,
                    felter: felter.clone(),
                    rendered_dokument_referanse: Some(referanse),
                })
            }
        }
    }

    fn sak_referanse(
        &self,
        sak_key: &SakKey,
        saker: &HashMap<Uuid, SakReferanse>,
    ) -> Result<SakReferanse, String> {
        match sak_key {
            SakKey::ClientReference(client_reference) => saker
                .get(client_reference)
                .cloned()
                .ok_or_else(|| format!(
                    "sak_key viser til client_reference {client_reference}, som ikke er opprettet \
                     med OpprettSak tidligere i denne synkrone batchen. Synkron arkivering slår \
                     ikke opp saker i Skuffen; opprett saken i samme batch, eller referer til den \
                     med arkivId."
                )),
            SakKey::ArkivId(arkiv_id) => Ok(SakReferanse {
                saksnummer: arkiv_id.clone(),
                kildesystem: None,
            }),
        }
    }
}

#[cfg(test)]
mod tests;
