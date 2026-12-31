//! start.gg's web-app API, reached with the operator's own browser session.
//!
//! The admin UI's Add Attendee dialog talks to `www.start.gg/api/-/gql`, a GraphQL endpoint authenticated by the browser's session cookie.
//! It can register any player into a tournament; the public API registers only the token's own account. This module sends the dialog's
//! two operations: the query that loads the tournament's passes and phases, and the `registerPlayer` mutation.
//!
//! The API is undocumented. The operation texts, headers and variable shapes mirror what the web app sent on 2026-12-31, and start.gg can
//! change them without notice. The cookie is a full-account credential: it is read from a file the operator names and never printed.

use std::{collections::HashMap, fs, path::Path, time::Duration};

use anyhow::{anyhow, bail, Context, Result};
use bracket_tools_startgg::StartGgId;
use reqwest::{
    header::{HeaderMap, HeaderValue, COOKIE, ORIGIN},
    Client, StatusCode,
};
use serde::{de::Error as DeError, Deserialize, Deserializer};
use serde_json::{json, Value};

const ENDPOINT: &str = "https://www.start.gg/api/-/gql";
const SITE_ORIGIN: &str = "https://www.start.gg";
/// Headers the web app sends with every operation.
const APP_HEADERS: [(&str, &str); 3] = [
    ("client-version", "20"),
    ("apollo-client-id", "smashgg-legacy"),
    ("x-web-source", "gg-web-rest"),
];
const USER_AGENT: &str = concat!("gg-admin/", env!("CARGO_PKG_VERSION"));
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

// The operation texts are the web app's own, byte for byte, in case the server only accepts texts it knows.
const REGISTRATION_SETUP_QUERY: &str = include_str!("web/add_attendee_modal.graphql");
const REGISTER_PLAYER_MUTATION: &str = include_str!("web/register_player.graphql");

/// The registration option type that holds a tournament's venue passes.
const PASS_OPTION_TYPE: &str = "tournament";
const COMPETITOR_VENUE_TYPE: &str = "competitor";
/// What the dialog sends as the pool when the operator picks none.
const NO_POOL: i64 = -1;

/// A logged-in start.gg browser session, replayed from its cookie.
pub struct WebSession {
    client: Client,
}

impl WebSession {
    /// Reads the session from a file holding the value of the `Cookie` header the browser sends to www.start.gg (a leading `Cookie:` is
    /// accepted).
    pub fn from_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path).with_context(|| format!("reading web session file {}", path.display()))?;

        Self::from_cookie(&raw).with_context(|| format!("web session file {}", path.display()))
    }

    fn from_cookie(raw: &str) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(COOKIE, cookie_header(raw)?);
        headers.insert(ORIGIN, HeaderValue::from_static(SITE_ORIGIN));
        for (name, value) in APP_HEADERS {
            headers.insert(name, HeaderValue::from_static(value));
        }
        let client = Client::builder()
            .default_headers(headers)
            .user_agent(USER_AGENT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .context("building the HTTP client")?;

        Ok(Self { client })
    }

    /// Loads what a registration into `tournament_id` needs besides the player. A read: nothing changes on start.gg.
    pub async fn registration_setup(&self, tournament_id: StartGgId) -> Result<RegistrationSetup> {
        let data = self
            .run(
                "AddAttendeeModal",
                REGISTRATION_SETUP_QUERY,
                json!({ "tournamentId": tournament_id }),
            )
            .await?;

        RegistrationSetup::from_data(data)
    }

    /// Registers `player` as a new attendee of the tournament, entered in `event_ids`.
    ///
    /// The reply is `registerPlayer: null` for a registration that landed, so `Ok` only means start.gg reported no error: re-read the
    /// events' entrants to confirm.
    pub async fn register_player(
        &self,
        tournament_id: StartGgId,
        setup: &RegistrationSetup,
        player: &WebPlayer,
        event_ids: &[StartGgId],
        paid: bool,
    ) -> Result<()> {
        let variables = setup.register_variables(tournament_id, player, event_ids, paid)?;
        self.run("RegisterPlayer", REGISTER_PLAYER_MUTATION, variables).await?;

        Ok(())
    }

    /// Sends one operation the way the web app does, as a one-element batch, and returns its `data`.
    async fn run(&self, operation_name: &str, query: &str, variables: Value) -> Result<Value> {
        let body = json!([{ "operationName": operation_name, "variables": variables, "query": query }]);
        let response = self
            .client
            .post(ENDPOINT)
            .json(&body)
            .send()
            .await
            .with_context(|| format!("sending {operation_name} to start.gg's web API"))?;

        let status = response.status();
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            bail!("start.gg's web API refused {operation_name} (HTTP {status}); the saved session may have expired");
        }
        if !status.is_success() {
            bail!("start.gg's web API answered {operation_name} with HTTP {status}");
        }
        let reply = response
            .json()
            .await
            .with_context(|| format!("{operation_name}: the reply was not JSON; the saved session may have expired"))?;

        operation_data(operation_name, reply)
    }
}

/// The player a registration names: start.gg's player id (not the user id) and the tag as the profile shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebPlayer {
    pub id: StartGgId,
    pub gamer_tag: String,
    pub prefix: Option<String>,
}

/// What a registration needs from the tournament: the competitor pass and the phase each event's new entrants start in.
#[derive(Debug, PartialEq, Eq)]
pub struct RegistrationSetup {
    pass_type_id: StartGgId,
    first_phases: HashMap<StartGgId, FirstPhase>,
}

/// An event's first phase by play order, where the Add Attendee dialog places a new entrant by default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstPhase {
    pub id: StartGgId,
    pub name: Option<String>,
}

impl RegistrationSetup {
    pub fn first_phase(&self, event_id: StartGgId) -> Option<&FirstPhase> {
        self.first_phases.get(&event_id)
    }

    fn from_data(data: Value) -> Result<Self> {
        let setup: SetupData = serde_json::from_value(data).context("unexpected shape in the tournament's registration setup")?;
        let tournament = setup
            .tournament
            .ok_or_else(|| anyhow!("the web session cannot see this tournament's registration setup"))?;

        let first_phases = tournament
            .events
            .unwrap_or_default()
            .into_iter()
            .filter_map(|event| {
                let first = event.phases.unwrap_or_default().into_iter().min_by_key(|phase| phase.phase_order)?;

                Some((
                    event.id,
                    FirstPhase {
                        id: first.id,
                        name: first.name,
                    },
                ))
            })
            .collect();

        Ok(Self {
            pass_type_id: competitor_pass(&tournament.registration_options.unwrap_or_default())?,
            first_phases,
        })
    }

    fn register_variables(&self, tournament_id: StartGgId, player: &WebPlayer, event_ids: &[StartGgId], paid: bool) -> Result<Value> {
        let events = event_ids
            .iter()
            .map(|event_id| {
                let phase = self
                    .first_phase(*event_id)
                    .ok_or_else(|| anyhow!("event {event_id} has no phase to place a new entrant in"))?;

                Ok(json!({ "eventId": event_id, "paid": paid, "phaseId": phase.id, "phaseGroupId": NO_POOL }))
            })
            .collect::<Result<Vec<Value>>>()?;

        Ok(json!({
            "tournamentId": tournament_id,
            "fields": {
                "passTypeId": self.pass_type_id,
                "venueFeePaid": paid,
                "events": events,
                "player": { "id": player.id, "prefix": player.prefix, "gamerTag": player.gamer_tag },
                "registrationOptions": [],
            },
        }))
    }
}

#[derive(Deserialize)]
struct SetupData {
    tournament: Option<SetupTournament>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetupTournament {
    events: Option<Vec<SetupEvent>>,
    registration_options: Option<Vec<RegistrationOption>>,
}

#[derive(Deserialize)]
struct SetupEvent {
    #[serde(deserialize_with = "web_id")]
    id: StartGgId,
    phases: Option<Vec<SetupPhase>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetupPhase {
    #[serde(deserialize_with = "web_id")]
    id: StartGgId,
    name: Option<String>,
    phase_order: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegistrationOption {
    option_type: String,
    values: Option<Vec<RegistrationValue>>,
}

#[derive(Deserialize)]
struct RegistrationValue {
    #[serde(deserialize_with = "web_id")]
    id: StartGgId,
    name: Option<String>,
    /// An object for a venue pass (`{"venueType": "competitor"}`), an empty array otherwise.
    additional: Option<Value>,
}

impl RegistrationValue {
    fn is_competitor_pass(&self) -> bool {
        let venue_type = self
            .additional
            .as_ref()
            .and_then(|extra| extra.get("venueType"))
            .and_then(Value::as_str);

        venue_type == Some(COMPETITOR_VENUE_TYPE)
    }
}

/// The web API writes ids as JSON numbers in most places and as strings in a few.
fn web_id<'de, D: Deserializer<'de>>(deserializer: D) -> Result<StartGgId, D::Error> {
    match Value::deserialize(deserializer)? {
        Value::Number(number) => number
            .as_u64()
            .ok_or_else(|| D::Error::custom(format!("id {number} is not an unsigned integer"))),
        Value::String(text) => text
            .parse()
            .map_err(|_| D::Error::custom(format!("id {text:?} is not an unsigned integer"))),
        other => Err(D::Error::custom(format!("id is neither a number nor a string: {other}"))),
    }
}

/// The pass a competitor registers under: the one marked as the competitor pass, or the tournament's only pass.
fn competitor_pass(options: &[RegistrationOption]) -> Result<StartGgId> {
    let passes: Vec<&RegistrationValue> = options
        .iter()
        .filter(|option| option.option_type == PASS_OPTION_TYPE)
        .flat_map(|option| option.values.iter().flatten())
        .collect();
    let competitor: Vec<&RegistrationValue> = passes.iter().copied().filter(|pass| pass.is_competitor_pass()).collect();

    match (competitor.as_slice(), passes.as_slice()) {
        ([only], _) | ([], [only]) => Ok(only.id),
        ([], []) => bail!("the tournament has no venue pass to register a player under"),
        _ => {
            let names: Vec<&str> = passes.iter().map(|pass| pass.name.as_deref().unwrap_or("?")).collect();
            bail!("cannot tell which venue pass is the competitor pass: {}", names.join(", "))
        }
    }
}

fn cookie_header(raw: &str) -> Result<HeaderValue> {
    let trimmed = raw.trim();
    let cookie = ["Cookie:", "cookie:"]
        .iter()
        .find_map(|label| trimmed.strip_prefix(label))
        .unwrap_or(trimmed)
        .trim();
    if cookie.is_empty() {
        bail!("is empty");
    }
    // The parse error is replaced so the cookie cannot leak through it.
    let mut value = HeaderValue::from_str(cookie).map_err(|_| anyhow!("does not hold a single-line Cookie header value"))?;
    value.set_sensitive(true);

    Ok(value)
}

/// Unwraps one operation's reply: the web app's batch answers with an array, one entry per operation.
fn operation_data(operation_name: &str, reply: Value) -> Result<Value> {
    let mut entry = match reply {
        Value::Array(mut entries) if !entries.is_empty() => entries.swap_remove(0),
        Value::Array(_) => bail!("{operation_name}: start.gg's web API answered with an empty batch"),
        single => single,
    };
    let messages: Vec<&str> = entry
        .get("errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|error| error.get("message").and_then(Value::as_str).unwrap_or("unnamed error"))
        .collect();
    if !messages.is_empty() {
        bail!("{operation_name}: {}", messages.join("; "));
    }

    Ok(entry.get_mut("data").map(Value::take).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::{cookie_header, operation_data, FirstPhase, RegistrationSetup, WebPlayer};

    const TOURNAMENT: u64 = 900;
    const SINGLES: u64 = 10;
    const DOUBLES: u64 = 11;

    /// The shape the Add Attendee dialog's setup query answers with.
    fn setup_data() -> Value {
        json!({
            "tournament": {
                "id": TOURNAMENT,
                "events": [
                    {
                        "id": SINGLES,
                        "name": "Singles",
                        "phases": [
                            { "id": 102, "name": "Top 8", "phaseOrder": 2, "state": "CREATED" },
                            { "id": 101, "name": "Bracket", "phaseOrder": 1, "state": "CREATED" },
                        ],
                        "phaseGroups": [{ "id": 500, "phaseId": 101, "displayIdentifier": "1", "state": 1 }],
                    },
                    { "id": "11", "name": "Doubles", "phases": null },
                ],
                "registrationOptions": [
                    {
                        "id": 70,
                        "optionType": "tournament",
                        "values": [
                            { "id": 71, "name": "Spectator", "additional": { "venueType": "spectator" } },
                            { "id": 72, "name": "Venue Fee", "additional": { "venueType": "competitor" } },
                        ],
                    },
                    { "id": 80, "optionType": "event", "values": [{ "id": 81, "name": "Singles", "additional": [] }] },
                ],
            },
        })
    }

    fn setup() -> RegistrationSetup {
        RegistrationSetup::from_data(setup_data()).unwrap()
    }

    fn player(prefix: Option<&str>) -> WebPlayer {
        WebPlayer {
            id: 4242,
            gamer_tag: "Zelda".to_string(),
            prefix: prefix.map(str::to_string),
        }
    }

    #[test]
    fn setup_picks_the_competitor_pass_and_each_events_first_phase() {
        let setup = setup();

        assert_eq!(setup.pass_type_id, 72);
        assert_eq!(
            setup.first_phase(SINGLES),
            Some(&FirstPhase {
                id: 101,
                name: Some("Bracket".to_string())
            })
        );
        assert_eq!(setup.first_phase(DOUBLES), None);
    }

    #[test]
    fn setup_takes_a_lone_unmarked_pass() {
        let mut data = setup_data();
        data["tournament"]["registrationOptions"][0]["values"] = json!([{ "id": 71, "name": "Entry", "additional": [] }]);

        assert_eq!(RegistrationSetup::from_data(data).unwrap().pass_type_id, 71);
    }

    #[test]
    fn setup_refuses_to_guess_between_unmarked_passes() {
        let mut data = setup_data();
        data["tournament"]["registrationOptions"][0]["values"] = json!([
            { "id": 71, "name": "Early", "additional": [] },
            { "id": 72, "name": "Late", "additional": [] },
        ]);

        let error = RegistrationSetup::from_data(data).unwrap_err().to_string();
        assert!(error.contains("Early, Late"), "{error}");
    }

    #[test]
    fn setup_reports_a_tournament_the_session_cannot_see() {
        let error = RegistrationSetup::from_data(json!({ "tournament": null })).unwrap_err().to_string();

        assert!(error.contains("cannot see"), "{error}");
    }

    #[test]
    fn register_variables_match_what_the_dialog_sends() {
        let variables = setup()
            .register_variables(TOURNAMENT, &player(Some("ABC")), &[SINGLES], true)
            .unwrap();

        assert_eq!(
            variables,
            json!({
                "tournamentId": 900,
                "fields": {
                    "passTypeId": 72,
                    "venueFeePaid": true,
                    "events": [{ "eventId": 10, "paid": true, "phaseId": 101, "phaseGroupId": -1 }],
                    "player": { "id": 4242, "prefix": "ABC", "gamerTag": "Zelda" },
                    "registrationOptions": [],
                },
            })
        );
    }

    #[test]
    fn register_variables_carry_unpaid_and_a_missing_prefix() {
        let variables = setup().register_variables(TOURNAMENT, &player(None), &[SINGLES], false).unwrap();

        assert_eq!(variables["fields"]["venueFeePaid"], json!(false));
        assert_eq!(variables["fields"]["events"][0]["paid"], json!(false));
        assert_eq!(variables["fields"]["player"]["prefix"], Value::Null);
    }

    #[test]
    fn register_variables_need_a_phase_for_every_event() {
        let error = setup()
            .register_variables(TOURNAMENT, &player(None), &[SINGLES, DOUBLES], true)
            .unwrap_err()
            .to_string();

        assert!(error.contains("event 11"), "{error}");
    }

    #[test]
    fn operation_data_unwraps_a_batch_reply() {
        let reply = json!([{ "data": { "registerPlayer": null }, "extensions": {} }]);

        assert_eq!(operation_data("RegisterPlayer", reply).unwrap(), json!({ "registerPlayer": null }));
    }

    #[test]
    fn operation_data_accepts_an_unbatched_reply() {
        assert_eq!(operation_data("X", json!({ "data": { "a": 1 } })).unwrap(), json!({ "a": 1 }));
    }

    #[test]
    fn operation_data_surfaces_graphql_errors() {
        let reply = json!([{ "data": null, "errors": [{ "message": "Not authorized" }, { "message": "Second" }] }]);
        let error = operation_data("RegisterPlayer", reply).unwrap_err().to_string();

        assert_eq!(error, "RegisterPlayer: Not authorized; Second");
    }

    #[test]
    fn cookie_header_strips_the_label_and_hides_the_value() {
        let value = cookie_header("Cookie: a=1; b=2\n").unwrap();

        assert_eq!(value.to_str().unwrap(), "a=1; b=2");
        assert!(value.is_sensitive());
    }

    #[test]
    fn cookie_header_rejects_empty_and_multi_line_files() {
        assert!(cookie_header("  \n").is_err());

        let error = cookie_header("a=1\nb=2").unwrap_err().to_string();
        assert!(!error.contains("a=1"), "{error}");
    }
}
