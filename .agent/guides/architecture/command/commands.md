# Commands

| Command | Beskrivelse | Notater |
| :--- | :--- | :--- |
| Opprett sak | Oppretter en sak og starter saksbehandling. | Saksbehandler, enhet eller begge må være satt. Sikri fyller ut enhet når bare saksbehandler er satt. |
| Avslutt sak | Avslutter en sak. | Kan IKKE journalføre og avskrive alle journalposter; da kan uferdige ting ligge igjen, og det kan være at dokumenter har kommet inn til saken fra andre steder og har ikke blitt sett/behandlet av et menneske. Planned: `SakPort::avslutt` |
| Opprett Journalpost Internt notat | Oppretter journalpost av type internt notat, journalfører og avskriver. | |
| Opprett Journalpost internt notat med vedlegg | Oppretter journalpost av type internt notat med vedlegg, journalfører og avskriver. | |
| Opprett Journalpost Inngående | Oppretter journalpost av type inngående, journalfører og avskriver. | |
| Opprett Journalpost Inngående med vedlegg | Oppretter journalpost av type inngående med vedlegg, journalfører og avskriver. | |
| Opprett Journalpost Utgående | Oppretter journalpost av type utgående, journalfører og avskriver. | |
| Opprett Journalpost Utgående med vedlegg | Oppretter journalpost av type utgående med vedlegg, journalfører og avskriver. | |
| Opprett Journalpost Utgående med vedlegg og utsending | Oppretter journalpost av type utgående med vedlegg, sender ut og avskriver. | |
| Opprett Journalpost Utgående med utsending | Oppretter journalpost av type utgående, sender ut og avskriver. | |

## Synkron arkivering (`arkiv.arkiver_synkront`)

Eget subjekt, samme request wire-typer som `arkiv.arkiver` (SKU-0026). Svarer
med arkivutfallet i selve request-replyen, uten å gå via
dekomponering/eksekvering i Postgres:

- Ingen `command_execution`/`operasjon`-persistens, ingen retry, ingen
  idempotency.
- En sak refereres med `SakKey::ArkivId`, eller med `SakKey::ClientReference`
  til en `OpprettSak` tidligere i samme batch. Det finnes intet oppslag mot
  Skuffens egen tilstand.
- `Opprett Journalpost Utgående*` avvises alltid: utgående journalposter
  venter på at RPA setter journalstatus, en ventetid uten øvre grense.
- Feiler kommando N, er 1..N-1 allerede arkivert i Sikri og rulles ikke
  tilbake.

Svaret er Skuffens egen `SynkronArkiveringKvittering`, ikke `lib-schemas` sin
`ArkiveringKvittering` (den flytter dit når det er bekvemt). Ett resultat per
kommando, med arkivets egne id-er:

```json
{"Ok":{"resultater":[
  {"command_id":"…","SakOpprettet":{"client_reference":"…","saksnummer":"2026/900001"}},
  {"command_id":"…","JournalpostOpprettet":{"client_reference":"…","saksnummer":"2026/900001","journalpost_id":10001}}
]}}
```

Ved feil: `feilet_command_id` peker på kommandoen som stoppet batchen (eller
er `null` hvis feilen ble oppdaget før noen kommando ble forsøkt, f.eks.
ugyldig payload eller manglende media). `resultater` lister kommandoene som
allerede lyktes:

```json
{"Error":{
  "message":"Batchen stoppet ved kommando 2 (OpprettInngåendeJournalpost): …",
  "feilet_command_id":"…",
  "resultater":[{"command_id":"…","SakOpprettet":{"client_reference":"…","saksnummer":"2026/900001"}}]
}}
```

## Kildesystem

`OpprettSak` og alle varianter av opprett journalpost har valgfritt
`kildesystem`. Ved opprettelse lagres verdien på entiteten i `sak_tilstand`
eller `journalpost_tilstand`. Utelatt felt og `null` betyr fravær.

Skuffen sender entitetens lagrede verdi som query-parameter til Sikri.
Avslutning og tildeling bruker sakens verdi og kan ikke sette en ny.
Vedlegg, statusendringer, avskriving og polling bruker journalpostens verdi,
ikke sakens. Mangler entiteten lokal kilde, utelates parameteren fra disse
kallene. Vanlige saksoppslag og saksoppslag under validering er uendret.

`lib-schemas` tag `1.8.4` har ikke feltet på `AvsluttSak` eller
`SettSaksansvarlig`; meldinger som oppgir det der, avvises som ukjent felt.
Klienter må vente til ny Skuffen er rullet ut før de sender `kildesystem`
på `OpprettSak`.

## Tildeling ved opprettelse av sak

`OpprettSak.saksbehandler_id` og `saksbehandler_enhet` er `Option<String>`.
Utelatt felt eller `null` betyr usatt; serialisering utelater usatte felt.
Minst ett felt må være satt, og oppgitte verdier må ikke være tomme eller bare
whitespace. Libs beskriver feltene uten tildelingsvalidering. Skuffen sjekker
tildelingen i batchkontrollen ved mottak, før noe lagres eller sendes videre.
Ugyldig tildeling avviser hele batchen med en kvittering som angir kommando,
årsak og hvordan feltene skal fylles ut, sammen med eventuelle andre batchfeil.

Fravær bevares som `NULL` i PostgreSQL og som utelatt felt i Sikri-requesten.
Skuffen utleder ikke enhet selv. En sak til fordeling kan også hentes uten
saksbehandler; query-responsen har allerede valgfrie saksbehandlerfelt.
Journalposter og `SettSaksansvarlig` beholder sine eksisterende kontrakter.

### Kompatibilitet og utrulling

Eksisterende klienter som sender begge felt som strenger støttes uendret på
samme subject og command-navn. Det kreves ingen samtidig klientoppgradering.
Eier har bekreftet at eksisterende klienter ikke sender blanke verdier.

1. Publiser schemas-endringen som en ny tag i `landdyrtilsyn-libs`;
    eksisterende tags endres ikke.
2. Skuffen bruker `lib-schemas` fra publisert tag `1.8.4` og `lib-sql` fra
   `1.8.1`, med `Cargo.lock` som resolved boundary. `lib-nats` beholdes på `1.7.7`.
   `lib-sql` bruker Postgres-backend direkte; Skuffen aktiverer derfor `macros`
   på sin egen SQLx-avhengighet for `sqlx::migrate!`.
3. Rull ut Skuffen og vent til gamle instanser er ute, før klienter begynner å
   sende meldinger med bare ett felt. Dette gjelder hele command-pipelinen,
   ikke bare request-reply-mottaket.
4. Klienter kan oppgradere uavhengig etterpå. Rust-kode som tar inn den nye
   schemas-taggen må bruke `Some(...)`/`None` for de to feltene.

Gamle Skuffen-instanser kan ikke lese meldinger som utelater et felt.
Rollback til gammel Skuffen krever derfor at nye meldingsformer stoppes og
at slike meldinger i inbox/ready-strømmene og uferdige saker med `NULL` i ett
tildelingsfelt håndteres før rollback.
