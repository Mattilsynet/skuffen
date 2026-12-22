# SKU-0026. Synkron arkivering ved siden av operasjonsbasert eksekvering

Date: 2026-12-22
Last-reviewed: 2026-12-22
Tier: B
Status: Accepted
Crates: skuffen, domain, application, infrastructure

## Related

Root: SKU-0026

## Context

`arkiv.arkiver` svarer med en kvittering for mottak (SKU-0024): selve
arkiveringen skjer asynkront via dekomponering og operasjonsbasert eksekvering
(SKU-0016), med statusoppdateringer på et eget subjekt. Noen klienter har
batcher der de selv vil vente på det ferdige arkivutfallet i samme kall i
stedet for å følge statusstrømmen, og vil ha en feil med en gang hvis
arkiveringen ikke lykkes.

Operasjonsbasert eksekvering er bygget for å tåle vilkårlig lange ventetider
(RPA-journalføring, polling, retry med backoff i opptil et døgn) og for
at-most-once ved en DB-feil midt i et arkivskriv. Et synkront kall kan ikke
vente på RPA og skal ikke skrive til de samme tabellene som det asynkrone
løpet eier.

## Decision

R1 [5]: Synkron arkivering er et eget løp, `SynkronArkiveringService`, som
kaller `ArkivGateway` direkte fra kommandoens egne felter. Det materialiserer
ingen rader i `command_execution`, `operasjon` eller fakta-tabellene, og deler
kun domenetypene og `ArkivGateway`-porten med det asynkrone løpet.

R2 [6]: Lytteren er `arkiv.arkiver_synkront`, et eget NATS-subjekt. Requesten
  bruker de samme wire-typene som `arkiv.arkiver`, men svaret er Skuffens egen
  `SynkronArkiveringKvittering`, ikke `ArkiveringKvittering` fra `lib-schemas`.
  Typen flytter til `lib-schemas` når det er bekvemt. Mediavalidering før
  arkivkall er delt kode med `CommandListener` (`media_validering`), slik at
  begge løpene avviser manglende opplastet innhold likt.

R3 [6]: En sak kan refereres med `SakKey::ArkivId` direkte, eller med
`SakKey::ClientReference` til en `OpprettSak` tidligere i samme synkrone
batch. Det finnes intet oppslag mot Skuffens egen tilstand; en
`client_reference` fra en tidligere, separat forespørsel kjennes ikke igjen.

R4 [6]: `OpprettUtgåendeJournalpost(MedUtsending)` avvises alltid synkront fordi
  utgående journalposter venter på at RPA setter `J` via `AvventJournalfort`,
  en ventetid uten øvre grense som ikke er forenlig med at kallet skal svare
  med en gang.

R5 [7]: Svaret bærer arkivets egne id-er for hver kommando (saksnummer,
  journalpost-id), ikke bare command_id-en, slik at klienten ikke må slå dem
  opp andre steder for å få den samme informasjonen tilbake.

R6 [7]: Feiler kommando N i en synkron batch, er kommando 1..N-1 allerede
arkivert i Sikri. Det rulles ikke tilbake. Svaret er
`SynkronArkiveringKvittering::Error` med `feilet_command_id` og ett resultat
per kommando som lyktes før feilen, slik at klienten vet nøyaktig hva som ble
arkivert og ikke arkiverer de samme kommandoene på nytt under en annen
command_id.

## Consequences

Enklere: klienter som ønsker et synkront svar, slipper å bygge egen
polling/subscription-logikk mot statusstrømmen for enkle, umiddelbare batcher
(opprett sak, inngående journalpost, internt notat).

Vanskeligere: synkron arkivering har ingen idempotency og ingen
mottaksjournal. En klient som ikke selv sporer hvilke command_id-er som ble
med i en feilet batch, kan ende med duplikater ved retry. Den har heller ingen
admin-historikk (SKU-0018) å reparere fra — en feilet synkron batch finnes
ikke igjen i `command_execution`.

Tradeoff teamet aksepterer: synkron arkivering dekker et snevrere
sett med kommandoer (ingen utgående journalpost) enn `arkiv.arkiver`, og det
er en villet begrensning, ikke en midlertidig mangel — utgående journalpost
kan ikke gjøres synkron uten å enten fjerne RPA-avhengigheten eller love en
responstid ingen kan garantere.

En egen kvitteringstype utenfor `lib-schemas` er også en bevisst tradeoff:
ingen klienter kan importere `SynkronArkiveringKvittering` som en delt type
før den eventuelt flytter dit, så Rust-klienter må definere den selv eller
lese JSON-en strukturløst inntil videre.
