//! Delt mediavalidering for `arkiv.arkiver` og `arkiv.arkiver_synkront`.
//!
//! Feil i oppslaget mot lageret er Skuffens feil, ikke klientens, og
//! returneres som `Err`.

use std::collections::HashSet;

use lib_schemas::skuffen::command::commands::{Command, CommandEnvelope};
use lib_schemas::skuffen::dokument::{Dokument, Dokumentform, Felt};

use crate::command::media::MediaStore;
use crate::command::nats::kvittering::{Mediafeil, MediafeilArt};

pub async fn validate_media(
    media_store: &dyn MediaStore,
    commands: &[CommandEnvelope<Command>],
) -> anyhow::Result<Vec<Mediafeil>> {
    let mut feil = Vec::new();

    for (posisjon, envelope) in commands.iter().enumerate() {
        let dokumenter = match &envelope.payload {
            Command::OpprettInngåendeJournalpost(command) => &command.felles.dokumenter,
            Command::OpprettUtgåendeJournalpost(command) => &command.felles.dokumenter,
            Command::OpprettUtgåendeJournalpostMedUtsending(command) => &command.felles.dokumenter,
            Command::OpprettInterntNotatJournalpost(command) => &command.felles.dokumenter,
            Command::OpprettSak(_) | Command::AvsluttSak(_) | Command::SettSaksansvarlig(_) => {
                continue;
            }
        };
        for (dokument, innhold) in dokumenter.iter().enumerate() {
            if let Some(art) = valider_dokument(media_store, innhold).await? {
                feil.push(Mediafeil {
                    posisjon,
                    dokument,
                    art,
                });
            }
        }
    }

    Ok(feil)
}

async fn valider_dokument(
    media_store: &dyn MediaStore,
    dokument: &Dokument,
) -> anyhow::Result<Option<MediafeilArt>> {
    let (referanse, mangler) = match &dokument.form {
        Dokumentform::Bytes {
            dokument_referanse,
            filtype: _,
        } => (
            *dokument_referanse,
            MediafeilArt::DokumentIkkeLastetOpp {
                dokument_referanse: *dokument_referanse,
            },
        ),
        Dokumentform::HtmlTemplate {
            mal_referanse,
            felter,
        } => {
            if !har_unike_felter(felter) {
                return Ok(Some(MediafeilArt::DuplikateMalfelter));
            }
            (
                *mal_referanse,
                MediafeilArt::MalIkkeLastetOpp {
                    mal_referanse: *mal_referanse,
                },
            )
        }
    };
    let finnes = media_store.exists(referanse).await?;
    Ok((!finnes).then_some(mangler))
}

fn har_unike_felter(felter: &[Felt]) -> bool {
    let mut sett = HashSet::with_capacity(felter.len());
    felter.iter().all(|felt| sett.insert(*felt))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tomme_malfelter_er_unike() {
        assert!(har_unike_felter(&[]));
    }

    #[test]
    fn ett_malfelt_er_unikt() {
        assert!(har_unike_felter(&[Felt::Saksnummer]));
    }

    #[test]
    fn samme_malfelt_to_ganger_er_ikke_unikt() {
        assert!(!har_unike_felter(&[Felt::Saksnummer, Felt::Saksnummer]));
    }
}
