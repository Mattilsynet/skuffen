//! Skuffens egen kvitteringstype for `arkiv.arkiver_synkront` (SKU-0026).
//!
//! Formen er bevisst lik `ArkiveringKvittering` fra `lib-schemas`
//! (`Ok { .. }` / `Error { .. }` som en serde-enum uten tag), slik at
//! klienter som allerede kan `arkiv.arkiver` kjenner seg igjen. Typen eies av
//! Skuffen selv, ikke `lib-schemas`: en ny `lib-schemas`-tag er ikke ønsket nå
//! (se SKU-0026). Den flytter dit når det er bekvemt.

use application::command::services::synkron_arkivering::{Kommandoresultat, SynkronUtfall};
use serde::Serialize;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub enum SynkronArkiveringKvittering {
    Ok {
        resultater: Vec<SynkronKommandoresultat>,
    },
    Error {
        message: String,
        /// `None` når feilen ble oppdaget før noen kommando ble forsøkt
        /// arkivert (ugyldig payload, manglende media, tom batch).
        feilet_command_id: Option<Uuid>,
        /// Kommandoene som ble arkivert før feilen. Tom hvis ingen.
        resultater: Vec<SynkronKommandoresultat>,
    },
}

/// `command_id` flates ut ved siden av utfallet, ikke nøstet under det, slik
/// at en klient kan lese `command_id` uten å først vite hvilken utfallsvariant
/// det er snakk om.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SynkronKommandoresultat {
    pub command_id: Uuid,
    #[serde(flatten)]
    pub utfall: SynkronUtfallDto,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub enum SynkronUtfallDto {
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

fn fra_utfall(utfall: SynkronUtfall) -> SynkronUtfallDto {
    match utfall {
        SynkronUtfall::SakOpprettet {
            client_reference,
            saksnummer,
        } => SynkronUtfallDto::SakOpprettet {
            client_reference,
            saksnummer,
        },
        SynkronUtfall::JournalpostOpprettet {
            client_reference,
            saksnummer,
            journalpost_id,
        } => SynkronUtfallDto::JournalpostOpprettet {
            client_reference,
            saksnummer,
            journalpost_id,
        },
        SynkronUtfall::SakAvsluttet { saksnummer } => SynkronUtfallDto::SakAvsluttet { saksnummer },
        SynkronUtfall::SaksansvarligSatt { saksnummer } => {
            SynkronUtfallDto::SaksansvarligSatt { saksnummer }
        }
    }
}

pub fn fra_kommandoresultat(resultat: Kommandoresultat) -> SynkronKommandoresultat {
    SynkronKommandoresultat {
        command_id: resultat.command_id,
        utfall: fra_utfall(resultat.utfall),
    }
}

pub fn fra_kommandoresultater(resultater: Vec<Kommandoresultat>) -> Vec<SynkronKommandoresultat> {
    resultater.into_iter().map(fra_kommandoresultat).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ok_svar_har_flat_command_id_per_resultat() {
        let command_id = Uuid::parse_str("00000000-0000-0000-0000-000000000001").unwrap();
        let client_reference = Uuid::parse_str("00000000-0000-0000-0000-000000000002").unwrap();
        let kvittering = SynkronArkiveringKvittering::Ok {
            resultater: vec![SynkronKommandoresultat {
                command_id,
                utfall: SynkronUtfallDto::SakOpprettet {
                    client_reference,
                    saksnummer: "2026/000001".to_string(),
                },
            }],
        };

        let value = serde_json::to_value(&kvittering).unwrap();

        assert_eq!(
            value,
            serde_json::json!({
                "Ok": {
                    "resultater": [{
                        "command_id": "00000000-0000-0000-0000-000000000001",
                        "SakOpprettet": {
                            "client_reference": "00000000-0000-0000-0000-000000000002",
                            "saksnummer": "2026/000001"
                        }
                    }]
                }
            })
        );
    }

    #[test]
    fn error_svar_baerer_feilet_command_id_og_tidligere_resultater() {
        let feilet_command_id = Uuid::parse_str("00000000-0000-0000-0000-000000000003").unwrap();
        let kvittering = SynkronArkiveringKvittering::Error {
            message: "Batchen stoppet ved kommando 2".to_string(),
            feilet_command_id: Some(feilet_command_id),
            resultater: Vec::new(),
        };

        let value = serde_json::to_value(&kvittering).unwrap();

        assert_eq!(
            value,
            serde_json::json!({
                "Error": {
                    "message": "Batchen stoppet ved kommando 2",
                    "feilet_command_id": "00000000-0000-0000-0000-000000000003",
                    "resultater": []
                }
            })
        );
    }

    #[test]
    fn error_oppdaget_foer_arkivering_har_ingen_feilet_command_id() {
        let kvittering = SynkronArkiveringKvittering::Error {
            message: "Ugyldig payload".to_string(),
            feilet_command_id: None,
            resultater: Vec::new(),
        };

        let value = serde_json::to_value(&kvittering).unwrap();

        assert_eq!(value["Error"]["feilet_command_id"], serde_json::Value::Null);
    }
}
