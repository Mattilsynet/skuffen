use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use domain::eksekvering::id::SkuffenDokumentId;
use domain::eksekvering::typer::{EksekveringFeil, StatusErrorCode};
use uuid::Uuid;

use crate::command::materialisering::{
    DokumentAttributter, JournalpostAttributter, SakAttributter,
};
use crate::command::model::test_fixtures;
use crate::command::ports::eksekvering_port::{
    ArkivGateway, Journalstatus, ObservertJournalstatus, OpprettJournalpostResultat,
    OpprettSakResultat,
};
use crate::command::{
    Arkivdel, Command, CommandEnvelope, Dokument, Dokumentform, JournalpostCommon,
    Korrespondansepart, OpprettJournalpostCommand, OpprettSakCommand, Parttype, SakKey,
    Tilgjengelighet,
};
use domain::eksekvering::html_template::TemplateFelt;

use super::{Kommandoresultat, SynkronArkiveringService, SynkronUtfall};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kall {
    OpprettSak,
    OpprettJournalpost {
        saksnummer: String,
    },
    LeggTilVedlegg {
        journalpost_id: i32,
    },
    SettStatus {
        journalpost_id: i32,
        status: &'static str,
    },
    Avskriv {
        journalpost_id: i32,
    },
    AvsluttSak {
        saksnummer: String,
    },
    SettSaksansvarlig {
        saksnummer: String,
    },
}

#[derive(Clone, Default)]
struct FakeGateway {
    kall: Arc<Mutex<Vec<Kall>>>,
    feil_pa: Arc<Mutex<Option<Kall>>>,
    journalpost_counter: Arc<Mutex<i32>>,
}

impl FakeGateway {
    fn kall(&self) -> Vec<Kall> {
        self.kall.lock().unwrap().clone()
    }

    fn feil_ved(mal: Kall) -> Self {
        Self {
            feil_pa: Arc::new(Mutex::new(Some(mal))),
            ..Default::default()
        }
    }

    fn sjekk(&self, kall: Kall) -> Result<(), EksekveringFeil> {
        self.kall.lock().unwrap().push(kall.clone());
        if self.feil_pa.lock().unwrap().as_ref() == Some(&kall) {
            return Err(EksekveringFeil::irrecoverable(
                "test_feil",
                "syntetisk testfeil",
                StatusErrorCode::ProcessingFailed,
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl ArkivGateway for FakeGateway {
    async fn opprett_sak(
        &self,
        _attributter: &SakAttributter,
    ) -> Result<OpprettSakResultat, EksekveringFeil> {
        self.sjekk(Kall::OpprettSak)?;
        Ok(OpprettSakResultat {
            saksnummer: "2026/000001".to_string(),
        })
    }

    async fn opprett_journalpost(
        &self,
        saksnummer: &str,
        _journalpost: &JournalpostAttributter,
        _hoveddokument: &DokumentAttributter,
    ) -> Result<OpprettJournalpostResultat, EksekveringFeil> {
        self.sjekk(Kall::OpprettJournalpost {
            saksnummer: saksnummer.to_string(),
        })?;
        let mut counter = self.journalpost_counter.lock().unwrap();
        *counter += 1;
        Ok(OpprettJournalpostResultat {
            journalpost_id: 10_000 + *counter,
        })
    }

    async fn legg_til_vedlegg(
        &self,
        journalpost_id: i32,
        _vedlegg: &DokumentAttributter,
        _kildesystem: Option<&str>,
    ) -> Result<Option<i32>, EksekveringFeil> {
        self.sjekk(Kall::LeggTilVedlegg { journalpost_id })?;
        Ok(Some(20_000))
    }

    async fn sett_journalpost_status(
        &self,
        journalpost_id: i32,
        status: Journalstatus,
        _kildesystem: Option<&str>,
    ) -> Result<(), EksekveringFeil> {
        self.sjekk(Kall::SettStatus {
            journalpost_id,
            status: status.as_arkivkode(),
        })
    }

    async fn avskriv_journalpost(
        &self,
        journalpost_id: i32,
        _kildesystem: Option<&str>,
        _merknad: Option<&str>,
    ) -> Result<(), EksekveringFeil> {
        self.sjekk(Kall::Avskriv { journalpost_id })
    }

    async fn hent_journalstatus(
        &self,
        _journalpost_id: i32,
        _kildesystem: Option<&str>,
    ) -> Result<ObservertJournalstatus, EksekveringFeil> {
        unreachable!("synkron arkivering venter aldri på observert journalstatus")
    }

    async fn avslutt_sak(
        &self,
        saksnummer: &str,
        _kildesystem: Option<&str>,
    ) -> Result<(), EksekveringFeil> {
        self.sjekk(Kall::AvsluttSak {
            saksnummer: saksnummer.to_string(),
        })
    }

    async fn sett_saksansvarlig(
        &self,
        saksnummer: &str,
        _saksbehandler_id: &str,
        _saksbehandler_enhet: &str,
        _kildesystem: Option<&str>,
    ) -> Result<(), EksekveringFeil> {
        self.sjekk(Kall::SettSaksansvarlig {
            saksnummer: saksnummer.to_string(),
        })
    }
}

struct FakeRender;

#[async_trait]
impl crate::command::services::eksekver_operasjon::RenderOperasjon for FakeRender {
    async fn render(
        &self,
        dokument_id: SkuffenDokumentId,
        _mal_referanse: Uuid,
        _felter: &[TemplateFelt],
        _saksnummer: Option<&str>,
    ) -> Result<Uuid, EksekveringFeil> {
        Ok(Uuid::from(dokument_id))
    }
}

fn tjeneste(gateway: FakeGateway) -> SynkronArkiveringService {
    SynkronArkiveringService::new(Box::new(gateway), Box::new(FakeRender))
}

fn internt_notat_envelope(sak_key: SakKey) -> (CommandEnvelope<Command>, Uuid) {
    let envelope = test_fixtures::envelope(test_fixtures::internt_notat(sak_key));
    let Command::OpprettInterntNotatJournalpost(OpprettJournalpostCommand::InterntNotat { felles }) =
        &envelope.payload
    else {
        unreachable!("fixturen lager alltid et internt notat");
    };
    let client_reference = felles.client_reference;
    (envelope, client_reference)
}

fn inngaende_envelope(sak_key: SakKey) -> (CommandEnvelope<Command>, Uuid) {
    let client_reference = Uuid::new_v4();
    let envelope = test_fixtures::envelope(Command::OpprettInngaaendeJournalpost(
        OpprettJournalpostCommand::Inngaende {
            felles: JournalpostCommon {
                client_reference,
                tittel: "Inngående journalpost".to_string(),
                dokument_dato: "2025-01-01".to_string(),
                saksbehandler: "Z12345".to_string(),
                saksbehandler_enhet: "42".to_string(),
                tilgjengelighet: Tilgjengelighet::Offentlig,
                dokumenter: vec![Dokument {
                    client_reference: Uuid::new_v4(),
                    tittel: "Hoveddokument".to_string(),
                    form: Dokumentform::Bytes {
                        dokument_referanse: Uuid::new_v4(),
                        filtype: "PDF".to_string(),
                    },
                }],
                sak_key,
                kildesystem: None,
            },
            avsender: Korrespondansepart {
                navn: "Avsender".to_string(),
                parttype: Parttype::Person,
            },
        },
    ));
    (envelope, client_reference)
}

fn opprett_sak_envelope() -> (CommandEnvelope<Command>, Uuid) {
    let client_reference = Uuid::new_v4();
    (
        CommandEnvelope::new(
            Uuid::new_v4(),
            Command::OpprettSak(OpprettSakCommand {
                client_reference,
                sakstittel: "Tilsynssak".to_string(),
                ordningsverdi: domain::model::sak::Ordningsverdi::new("123".to_string()).unwrap(),
                arkivdel: Arkivdel::Tilsynsdivisjonene,
                saksbehandler_id: Some("Z99999".to_string()),
                saksbehandler_enhet: Some("42".to_string()),
                tilgjengelighet: Tilgjengelighet::Offentlig,
                kildesystem: None,
            }),
        ),
        client_reference,
    )
}

#[tokio::test]
async fn opprett_sak_og_internt_notat_arkiveres_synkront_og_umiddelbart() {
    let gateway = FakeGateway::default();
    let tjeneste = tjeneste(gateway.clone());
    let (sak_envelope, sak_client_reference) = opprett_sak_envelope();
    let sak_command_id = sak_envelope.command_id;
    let (notat_envelope, notat_client_reference) =
        internt_notat_envelope(SakKey::ClientReference(sak_client_reference));
    let notat_command_id = notat_envelope.command_id;

    let resultat = tjeneste
        .handle(vec![sak_envelope, notat_envelope])
        .await
        .expect("begge kommandoene skal lykkes");

    assert_eq!(
        resultat,
        vec![
            Kommandoresultat {
                command_id: sak_command_id,
                utfall: SynkronUtfall::SakOpprettet {
                    client_reference: sak_client_reference,
                    saksnummer: "2026/000001".to_string(),
                },
            },
            Kommandoresultat {
                command_id: notat_command_id,
                utfall: SynkronUtfall::JournalpostOpprettet {
                    client_reference: notat_client_reference,
                    saksnummer: "2026/000001".to_string(),
                    journalpost_id: 10_001,
                },
            },
        ]
    );
    assert_eq!(
        gateway.kall(),
        vec![
            Kall::OpprettSak,
            Kall::OpprettJournalpost {
                saksnummer: "2026/000001".to_string()
            },
            Kall::SettStatus {
                journalpost_id: 10_001,
                status: "J"
            },
        ]
    );
}

#[tokio::test]
async fn inngaende_journalpost_journalfores_og_avskrives_i_samme_kall() {
    let gateway = FakeGateway::default();
    let tjeneste = tjeneste(gateway.clone());
    let (envelope, client_reference) =
        inngaende_envelope(SakKey::ArkivId("2026/000002".to_string()));
    let command_id = envelope.command_id;

    let resultat = tjeneste
        .handle(vec![envelope])
        .await
        .expect("inngående journalpost skal lykkes synkront");

    assert_eq!(
        resultat,
        vec![Kommandoresultat {
            command_id,
            utfall: SynkronUtfall::JournalpostOpprettet {
                client_reference,
                saksnummer: "2026/000002".to_string(),
                journalpost_id: 10_001,
            },
        }]
    );
    assert_eq!(
        gateway.kall(),
        vec![
            Kall::OpprettJournalpost {
                saksnummer: "2026/000002".to_string()
            },
            Kall::SettStatus {
                journalpost_id: 10_001,
                status: "J"
            },
            Kall::Avskriv {
                journalpost_id: 10_001
            },
        ]
    );
}

#[tokio::test]
async fn utgaaende_journalpost_avvises_umiddelbart() {
    let tjeneste = tjeneste(FakeGateway::default());
    let felles = JournalpostCommon {
        client_reference: Uuid::new_v4(),
        tittel: "Utgående journalpost".to_string(),
        dokument_dato: "2025-01-01".to_string(),
        saksbehandler: "Z12345".to_string(),
        saksbehandler_enhet: "42".to_string(),
        tilgjengelighet: Tilgjengelighet::Offentlig,
        dokumenter: vec![Dokument {
            client_reference: Uuid::new_v4(),
            tittel: "Hoveddokument".to_string(),
            form: Dokumentform::Bytes {
                dokument_referanse: Uuid::new_v4(),
                filtype: "PDF".to_string(),
            },
        }],
        sak_key: SakKey::ArkivId("2026/000003".to_string()),
        kildesystem: None,
    };
    let envelope = CommandEnvelope::new(
        Uuid::new_v4(),
        Command::OpprettUtgaaendeJournalpost(OpprettJournalpostCommand::Utgaaende {
            felles,
            mottakere: vec![Korrespondansepart {
                navn: "Mottaker".to_string(),
                parttype: Parttype::Virksomhet,
            }],
        }),
    );

    let (utforte, feil) = tjeneste
        .handle(vec![envelope])
        .await
        .expect_err("utgående journalpost skal avvises synkront");

    assert!(utforte.is_empty());
    assert_eq!(feil.posisjon, 0);
    assert!(feil.melding.contains("Utgående journalposter"));
}

#[tokio::test]
async fn ukjent_client_reference_i_batchen_feiler_med_en_gang() {
    let tjeneste = tjeneste(FakeGateway::default());
    let (envelope, _) = internt_notat_envelope(SakKey::ClientReference(Uuid::new_v4()));

    let (utforte, feil) = tjeneste
        .handle(vec![envelope])
        .await
        .expect_err("ukjent sak i batchen skal feile");

    assert!(utforte.is_empty());
    assert_eq!(feil.posisjon, 0);
    assert!(feil.melding.contains("ikke er opprettet"));
}

#[tokio::test]
async fn feil_midt_i_batchen_rapporterer_hva_som_allerede_er_arkivert() {
    let gateway = FakeGateway::feil_ved(Kall::OpprettJournalpost {
        saksnummer: "2026/000001".to_string(),
    });
    let tjeneste = tjeneste(gateway);
    let (sak_envelope, sak_client_reference) = opprett_sak_envelope();
    let sak_command_id = sak_envelope.command_id;
    let (notat_envelope, _) = internt_notat_envelope(SakKey::ClientReference(sak_client_reference));

    let (utforte, feil) = tjeneste
        .handle(vec![sak_envelope, notat_envelope])
        .await
        .expect_err("andre kommando skal feile");

    assert_eq!(
        utforte,
        vec![Kommandoresultat {
            command_id: sak_command_id,
            utfall: SynkronUtfall::SakOpprettet {
                client_reference: sak_client_reference,
                saksnummer: "2026/000001".to_string(),
            },
        }]
    );
    assert_eq!(feil.posisjon, 1);
    assert_eq!(feil.melding, "syntetisk testfeil");
}
