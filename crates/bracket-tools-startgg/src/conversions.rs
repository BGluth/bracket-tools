use bracket_tools_startgg_schema::{
    admin_probe::{self, AdminProbe},
    delete_phase::DeletePhase,
    entrant,
    enums::{ActivityState, BracketType},
    generate_registration_token::GenerateRegistrationToken,
    get_event_bracket::{self, GetEventBracket},
    get_event_characters::GetEventCharacters,
    get_event_entrants::GetEventEntrants,
    get_event_standings::{self, GetEventStandings},
    get_event_structure::{self, GetEventStructure},
    get_events_for_tournament::GetEventsForTournament,
    get_games_for_set::{self, GetGamesOfSet},
    get_participants_for_tournament::{self, GetParticipantsForTournament},
    get_phase_seeds::{self, GetPhaseSeeds},
    get_player_for_player_id::GetPlayerForPlayerId,
    get_sets_for_event::{self, GetSetsForEvent},
    get_tournament_for_id::{self, GetTournamentForId},
    get_tournament_header::GetTournamentHeader,
    get_tournaments_for_owner::{self, GetTournamentsForOwner},
    get_user_profile::GetUserProfile,
    mark_set_called::MarkSetCalled,
    mark_set_in_progress::MarkSetInProgress,
    register_for_tournament::RegisterForTournament,
    report_bracket_set::ReportBracketSet,
    scalars::{Id as ScalarId, Timestamp},
    update_phase_seeding::UpdatePhaseSeeding,
    upsert_phase::UpsertPhase,
};
use thiserror::Error;

use crate::gg_data_types::{GgCharacterSelection, HydratedGgGame, HydratedGgPlayer, HydratedGgSet, Matchup, SlotData, StartGgId};

#[derive(Debug, Error)]
pub enum GgConversionError {
    #[error("missing field `{field}` on `{entity}`")]
    MissingField { entity: &'static str, field: &'static str },
    #[error("invalid ID: {0}")]
    InvalidId(String),
}

fn parse_gg_id(id: &cynic::Id) -> Result<StartGgId, GgConversionError> {
    id.inner()
        .parse::<u64>()
        .map_err(|_| GgConversionError::InvalidId(id.inner().to_string()))
}

trait Required<T> {
    fn required(self, entity: &'static str, field: &'static str) -> Result<T, GgConversionError>;
}

impl<T> Required<T> for Option<T> {
    fn required(self, entity: &'static str, field: &'static str) -> Result<T, GgConversionError> {
        self.ok_or(GgConversionError::MissingField { entity, field })
    }
}

/// One page of a paginated connection: the items it yielded plus the total page
/// count reported by the connection's `pageInfo` (used to drive the fetch loop).
#[derive(Debug)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub total_pages: i32,
}

/// Wraps a player query response with the known player ID (from query variables).
pub struct PlayerQueryResult {
    pub id: StartGgId,
    pub response: GetPlayerForPlayerId,
}

/// Wraps a set/games query response with the known set ID (from query variables).
pub struct SetQueryResult {
    pub id: StartGgId,
    pub response: GetGamesOfSet,
}

fn tournament_ref(response: &GetTournamentForId) -> Result<&get_tournament_for_id::Tournament, GgConversionError> {
    response.tournament.as_ref().required("GetTournamentForId", "tournament")
}

/// Pulls the participant player IDs out of a single page of a tournament's
/// `participants` connection, skipping any nodes with missing or unparseable IDs.
fn participant_ids_from_connection(participants: Option<&get_tournament_for_id::ParticipantConnection>) -> Vec<StartGgId> {
    participants
        .and_then(|pc| pc.nodes.as_ref())
        .map(|nodes| {
            nodes
                .iter()
                .flatten()
                .filter_map(|p| p.player.as_ref())
                .filter_map(|p| p.id.as_ref())
                .filter_map(|id| parse_gg_id(id).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Extracts one page of participant IDs plus the connection's total page count
/// (defaulting to 1 when `pageInfo` is absent). Suitable as the `extract_page`
/// argument to [`GGProvider::fetch_all_pages`](crate::provider).
pub fn extract_tournament_participants_page(response: &GetTournamentForId) -> Result<Page<StartGgId>, GgConversionError> {
    let participants = tournament_ref(response)?.participants.as_ref();
    let total_pages = participants
        .and_then(|pc| pc.page_info.as_ref())
        .and_then(|pi| pi.total_pages)
        .unwrap_or(1);

    Ok(Page {
        items: participant_ids_from_connection(participants),
        total_pages,
    })
}

/// Reads the tournament name, present on every page's response.
pub fn tournament_name(response: &GetTournamentForId) -> Result<String, GgConversionError> {
    tournament_ref(response)?.name.clone().required("Tournament", "name")
}

/// Extracts one page of an event's sets plus the connection's total page count
/// (defaulting to 1 when `pageInfo` is absent). Suitable as the `extract_page`
/// argument to [`GGProvider::fetch_all_pages`](crate::provider).
pub fn extract_event_sets_page(response: &GetSetsForEvent) -> Result<Page<get_sets_for_event::Set>, GgConversionError> {
    let sets = response.event.as_ref().required("GetSetsForEvent", "event")?.sets.as_ref();

    let total_pages = sets.and_then(|sc| sc.page_info.as_ref()).and_then(|pi| pi.total_pages).unwrap_or(1);
    let items = sets
        .and_then(|sc| sc.nodes.as_ref())
        .map(|nodes| nodes.iter().flatten().cloned().collect())
        .unwrap_or_default();

    Ok(Page { items, total_pages })
}

/// Unwraps the event from a structure query response.
pub fn extract_event_structure(response: GetEventStructure) -> Result<get_event_structure::Event, GgConversionError> {
    response.event.required("GetEventStructure", "event")
}

/// The set fields returned by the `markSet*` mutations.
///
/// `state` is start.gg's undocumented Int; values observed here are evidence
/// for the scheduler's state map. A non-numeric set ID (e.g. `preview_*`)
/// yields `id: None` rather than an error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetMutationResult {
    pub id: Option<StartGgId>,
    pub state: Option<i32>,
    pub started_at: Option<Timestamp>,
    pub completed_at: Option<Timestamp>,
}

/// The two mutation payloads are module-local twins; one conversion serves both.
macro_rules! impl_set_mutation_result_from {
    ($set_ty:ty) => {
        impl From<$set_ty> for SetMutationResult {
            fn from(set: $set_ty) -> Self {
                Self {
                    id: set.id.as_ref().and_then(|id| id.inner().parse::<u64>().ok()),
                    state: set.state,
                    started_at: set.started_at,
                    completed_at: set.completed_at,
                }
            }
        }
    };
}

impl_set_mutation_result_from!(bracket_tools_startgg_schema::mark_set_called::Set);
impl_set_mutation_result_from!(bracket_tools_startgg_schema::mark_set_in_progress::Set);
impl_set_mutation_result_from!(bracket_tools_startgg_schema::report_bracket_set::Set);

/// Unwraps a `markSetCalled` mutation response.
pub fn extract_mark_set_called(response: MarkSetCalled) -> Result<SetMutationResult, GgConversionError> {
    response.mark_set_called.required("MarkSetCalled", "markSetCalled").map(Into::into)
}

/// Unwraps a `markSetInProgress` mutation response.
pub fn extract_mark_set_in_progress(response: MarkSetInProgress) -> Result<SetMutationResult, GgConversionError> {
    response
        .mark_set_in_progress
        .required("MarkSetInProgress", "markSetInProgress")
        .map(Into::into)
}

/// Unwraps a `reportBracketSet` mutation response. The mutation returns every
/// affected set (the reported one plus any it advanced); the entry matching
/// `reported_id` is the payload of record, falling back to the first entry.
pub fn extract_report_bracket_set(response: ReportBracketSet, reported_id: StartGgId) -> Result<SetMutationResult, GgConversionError> {
    let sets: Vec<SetMutationResult> = response
        .report_bracket_set
        .required("ReportBracketSet", "reportBracketSet")?
        .into_iter()
        .flatten()
        .map(Into::into)
        .collect();
    let mine = sets.iter().find(|s| s.id == Some(reported_id)).cloned();
    mine.or_else(|| sets.into_iter().next()).ok_or(GgConversionError::MissingField {
        entity: "ReportBracketSet",
        field: "reportBracketSet[0]",
    })
}

/// One playable character of an event's videogame. `id` is the numeric
/// vocabulary `reportBracketSet` selections use. Serde: rosters are static
/// per videogame, so callers cache them on disk.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CharacterInfo {
    pub id: i32,
    pub name: String,
}

/// Flattens a characters query response; infallible by design (an event
/// without character data simply yields an empty roster).
pub fn extract_event_characters(response: GetEventCharacters) -> Vec<CharacterInfo> {
    response
        .event
        .and_then(|e| e.videogame)
        .and_then(|v| v.characters)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|c| {
            Some(CharacterInfo {
                id: c.id?.inner().parse().ok()?,
                name: c.name?,
            })
        })
        .collect()
}

/// One event listed by a tournament: the full event slug (the form every
/// per-event query takes) plus its display name and videogame name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventInfo {
    pub slug: String,
    pub name: Option<String>,
    pub videogame: Option<String>,
}

/// Flattens a tournament-events response; infallible by design (an unknown
/// tournament simply yields no events).
pub fn extract_tournament_events(response: GetEventsForTournament) -> Vec<EventInfo> {
    response
        .tournament
        .and_then(|t| t.events)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            Some(EventInfo {
                slug: e.slug?,
                name: e.name,
                videogame: e.videogame.and_then(|v| v.name),
            })
        })
        .collect()
}

/// What the admin probe learned about the current token.
///
/// `admins` is start.gg's admin-only field: `None` means the server hid it
/// from this token — itself evidence of a non-admin. Non-numeric ids are
/// skipped rather than erroring (the probe is advisory).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdminProbeResult {
    pub current_user: Option<StartGgId>,
    pub admins: Option<Vec<StartGgId>>,
}

impl AdminProbeResult {
    /// True only when both halves resolved and the token's user is listed.
    pub fn is_admin(&self) -> bool {
        match (&self.current_user, &self.admins) {
            (Some(me), Some(admins)) => admins.contains(me),
            _ => false,
        }
    }
}

/// Flattens an admin-probe response; infallible by design (absence is signal).
pub fn extract_admin_probe(response: AdminProbe) -> AdminProbeResult {
    let parse = |id: admin_probe::User| id.id.and_then(|id| id.inner().parse::<u64>().ok());
    AdminProbeResult {
        current_user: response.current_user.and_then(parse),
        admins: response
            .tournament
            .and_then(|t| t.admins)
            .map(|admins| admins.into_iter().flatten().filter_map(parse).collect()),
    }
}

fn parse_scalar_id(id: &ScalarId) -> Option<StartGgId> {
    id.inner().parse::<u64>().ok()
}

/// A tournament event as listed by the admin roster query: the numeric id the
/// registration mutations take, plus display fields. Serde: rosters are
/// cached on disk by callers (past tournaments' rosters are frozen).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AdminEvent {
    pub id: StartGgId,
    pub slug: String,
    pub name: Option<String>,
}

/// The page-1 header of the admin roster query: tournament identity, start
/// date (unix seconds), and event list (the slug → id vocabulary for
/// registration).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AdminTournament {
    pub id: Option<StartGgId>,
    pub name: Option<String>,
    pub start_at: Option<i64>,
    pub events: Vec<AdminEvent>,
}

/// One tournament participant through the admin lens. `user_id` is the handle
/// the registration mutations take; a participant without a user account
/// (e.g. an admin-created shell) carries `None` and cannot be targeted.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AdminParticipant {
    pub id: Option<StartGgId>,
    pub gamer_tag: String,
    pub prefix: Option<String>,
    pub checked_in: bool,
    pub verified: bool,
    pub user_id: Option<StartGgId>,
    pub user_slug: Option<String>,
    pub event_ids: Vec<StartGgId>,
}

/// Extracts the tournament header from (any page of) an admin roster
/// response. Errors when the tournament is missing entirely (bad slug).
pub fn extract_admin_tournament(response: &GetParticipantsForTournament) -> Result<AdminTournament, GgConversionError> {
    let tournament = admin_tournament_ref(response)?;

    Ok(AdminTournament {
        id: tournament.id.as_ref().and_then(parse_scalar_id),
        name: tournament.name.clone(),
        start_at: tournament.start_at.map(|ts| ts.0),
        events: admin_events(tournament.events.as_ref()),
    })
}

/// Extracts one page of admin participants plus the connection's total page
/// count. Suitable as the `extract_page` argument to
/// [`GGProvider::fetch_all_pages`](crate::provider).
pub fn extract_admin_participants_page(response: &GetParticipantsForTournament) -> Result<Page<AdminParticipant>, GgConversionError> {
    let participants = admin_tournament_ref(response)?.participants.as_ref();

    let total_pages = participants
        .and_then(|pc| pc.page_info.as_ref())
        .and_then(|pi| pi.total_pages)
        .unwrap_or(1);
    let items = participants
        .and_then(|pc| pc.nodes.as_ref())
        .map(|nodes| nodes.iter().flatten().filter_map(admin_participant).collect())
        .unwrap_or_default();

    Ok(Page { items, total_pages })
}

fn admin_tournament_ref(
    response: &GetParticipantsForTournament,
) -> Result<&get_participants_for_tournament::Tournament, GgConversionError> {
    response.tournament.as_ref().required("GetParticipantsForTournament", "tournament")
}

fn admin_events(events: Option<&Vec<Option<get_participants_for_tournament::Event>>>) -> Vec<AdminEvent> {
    events
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            Some(AdminEvent {
                id: e.id.as_ref().and_then(parse_scalar_id)?,
                slug: e.slug.clone()?,
                name: e.name.clone(),
            })
        })
        .collect()
}

fn admin_participant(p: &get_participants_for_tournament::Participant) -> Option<AdminParticipant> {
    Some(AdminParticipant {
        id: p.id.as_ref().and_then(parse_scalar_id),
        gamer_tag: p.gamer_tag.clone()?,
        prefix: p.prefix.clone().filter(|prefix| !prefix.is_empty()),
        checked_in: p.checked_in.unwrap_or(false),
        verified: p.verified.unwrap_or(false),
        user_id: p.user.as_ref().and_then(|u| u.id.as_ref()).and_then(parse_scalar_id),
        user_slug: p.user.as_ref().and_then(|u| u.slug.clone()),
        event_ids: admin_events(p.events.as_ref()).into_iter().map(|e| e.id).collect(),
    })
}

/// Unwraps a `generateRegistrationToken` mutation response.
pub fn extract_registration_token(response: GenerateRegistrationToken) -> Result<String, GgConversionError> {
    response
        .generate_registration_token
        .required("GenerateRegistrationToken", "generateRegistrationToken")
}

/// The participant returned by `registerForTournament`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredParticipant {
    pub id: Option<StartGgId>,
    pub gamer_tag: Option<String>,
}

/// Unwraps a `registerForTournament` mutation response.
pub fn extract_register_for_tournament(response: RegisterForTournament) -> Result<RegisteredParticipant, GgConversionError> {
    let participant = response
        .register_for_tournament
        .required("RegisterForTournament", "registerForTournament")?;

    Ok(RegisteredParticipant {
        id: participant.id.as_ref().and_then(parse_scalar_id),
        gamer_tag: participant.gamer_tag,
    })
}

/// The lightweight tournament header: identity, start date (unix seconds),
/// and owner — the seed for series discovery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TournamentHeader {
    pub id: Option<StartGgId>,
    pub slug: Option<String>,
    pub name: Option<String>,
    pub start_at: Option<i64>,
    pub owner_id: Option<StartGgId>,
}

/// Unwraps a tournament-header response. Errors when the tournament is
/// missing entirely (bad slug).
pub fn extract_tournament_header(response: GetTournamentHeader) -> Result<TournamentHeader, GgConversionError> {
    let tournament = response.tournament.required("GetTournamentHeader", "tournament")?;

    Ok(TournamentHeader {
        id: tournament.id.as_ref().and_then(parse_scalar_id),
        slug: tournament.slug,
        name: tournament.name,
        start_at: tournament.start_at.map(|ts| ts.0),
        owner_id: tournament.owner.and_then(|owner| owner.id).as_ref().and_then(parse_scalar_id),
    })
}

/// One tournament from a filtered tournament listing (series-scan material).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TournamentSummary {
    pub id: StartGgId,
    pub slug: String,
    pub name: Option<String>,
    pub start_at: Option<i64>,
}

/// Extracts one page of a filtered tournament listing plus the connection's
/// total page count. A missing connection (nothing matched the filter) is an
/// empty page, not an error. Suitable as the `extract_page` argument to
/// [`GGProvider::fetch_all_pages`](crate::provider).
pub fn extract_tournaments_page(response: &GetTournamentsForOwner) -> Result<Page<TournamentSummary>, GgConversionError> {
    let connection = response.tournaments.as_ref();

    let total_pages = connection
        .and_then(|c| c.page_info.as_ref())
        .and_then(|pi| pi.total_pages)
        .unwrap_or(1);
    let items = connection
        .and_then(|c| c.nodes.as_ref())
        .map(|nodes| nodes.iter().flatten().filter_map(tournament_summary).collect())
        .unwrap_or_default();

    Ok(Page { items, total_pages })
}

fn tournament_summary(t: &get_tournaments_for_owner::Tournament) -> Option<TournamentSummary> {
    Some(TournamentSummary {
        id: t.id.as_ref().and_then(parse_scalar_id)?,
        slug: t.slug.clone()?,
        name: t.name.clone(),
        start_at: t.start_at.map(|ts| ts.0),
    })
}

impl TryFrom<PlayerQueryResult> for HydratedGgPlayer {
    type Error = GgConversionError;

    fn try_from(result: PlayerQueryResult) -> Result<Self, Self::Error> {
        let player = result.response.player.required("GetPlayerForPlayerId", "player")?;

        let gamer_tag = player.gamer_tag.required("Player", "gamer_tag")?;

        Ok(HydratedGgPlayer {
            id: result.id,
            gamer_tag,
            prefix: player.prefix,
        })
    }
}

impl TryFrom<SetQueryResult> for HydratedGgSet {
    type Error = GgConversionError;

    fn try_from(result: SetQueryResult) -> Result<Self, Self::Error> {
        let set = result.response.set.required("GetGamesOfSet", "set")?;

        let games = set.games.unwrap_or_default().into_iter().flatten().map(convert_game).collect();

        let matchup = extract_matchup(set.slots);

        Ok(HydratedGgSet {
            id: result.id,
            completed_at: None,
            round: None,
            matchup,
            games,
        })
    }
}

fn convert_game(game: get_games_for_set::Game) -> HydratedGgGame {
    let selections = game
        .selections
        .unwrap_or_default()
        .into_iter()
        .flatten()
        .map(|sel| GgCharacterSelection {
            character_id: sel.character.and_then(|c| c.id).and_then(|id| parse_gg_id(&id).ok()),
        })
        .collect();

    HydratedGgGame {
        id: None,
        winner_id: game.winner_id.map(|id| id as u64),
        selections,
    }
}

/// Tries to build a `Matchup::Singles` from two slots. Returns `None` if
/// fewer than two slots have valid entrant + player data.
fn extract_matchup(slots: Option<Vec<Option<get_games_for_set::SetSlot>>>) -> Option<Matchup> {
    let slots = slots.unwrap_or_default();
    let mut slot_iter = slots.iter().flatten();

    let left = extract_slot(slot_iter.next()?)?;
    let right = extract_slot(slot_iter.next()?)?;

    Some(Matchup::Singles { left, right })
}

fn extract_slot(slot: &get_games_for_set::SetSlot) -> Option<SlotData> {
    let standing = slot.standing.as_ref()?;
    let entrant = standing.entrant.as_ref()?;

    let entrant_id = parse_gg_id(entrant.id.as_ref()?).ok()?;
    let player_id = slot_player_id(entrant)?;
    let score = slot_score(standing);

    Some(SlotData {
        entrant_id,
        player_id,
        score,
    })
}

fn slot_player_id(entrant: &get_games_for_set::Entrant) -> Option<StartGgId> {
    let player = entrant.participants.as_ref()?.iter().flatten().next()?.player.as_ref()?;
    parse_gg_id(player.id.as_ref()?).ok()
}

fn slot_score(standing: &get_games_for_set::Standing) -> Option<f64> {
    standing.stats.as_ref()?.score.as_ref()?.value
}

/// One phase of an event's bracket through the admin lens. `group_count` is
/// the pool count start.gg was configured with; `groups` lists the groups
/// that currently exist (empty on a mutation response, which doesn't return
/// them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseInfo {
    pub id: StartGgId,
    pub name: Option<String>,
    pub bracket_type: Option<BracketType>,
    pub group_count: Option<i32>,
    pub num_seeds: Option<i32>,
    pub phase_order: Option<i32>,
    pub state: Option<ActivityState>,
    pub groups: Vec<PhaseGroupInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseGroupInfo {
    pub id: StartGgId,
    pub display_identifier: Option<String>,
}

/// An event's bracket structure: identity plus its phases in play order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventBracket {
    pub id: StartGgId,
    pub name: Option<String>,
    pub slug: Option<String>,
    pub state: Option<ActivityState>,
    pub num_entrants: i32,
    pub phases: Vec<PhaseInfo>,
}

/// Unwraps an event-bracket response. Errors when the event is missing
/// entirely (bad id). Phases come back sorted by `phase_order`.
pub fn extract_event_bracket(response: GetEventBracket) -> Result<EventBracket, GgConversionError> {
    let event = response.event.required("GetEventBracket", "event")?;
    let mut phases: Vec<PhaseInfo> = event.phases.into_iter().flatten().flatten().filter_map(phase_info).collect();
    phases.sort_by_key(|p| p.phase_order);

    Ok(EventBracket {
        id: event
            .id
            .as_ref()
            .and_then(parse_scalar_id)
            .required("GetEventBracket", "event.id")?,
        name: event.name,
        slug: event.slug,
        state: event.state,
        num_entrants: event.num_entrants.unwrap_or(0),
        phases,
    })
}

fn phase_info(p: get_event_bracket::Phase) -> Option<PhaseInfo> {
    let groups = p
        .phase_groups
        .and_then(|c| c.nodes)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|g| {
            Some(PhaseGroupInfo {
                id: g.id.as_ref().and_then(parse_scalar_id)?,
                display_identifier: g.display_identifier,
            })
        })
        .collect();

    Some(PhaseInfo {
        id: p.id.as_ref().and_then(parse_scalar_id)?,
        name: p.name,
        bracket_type: p.bracket_type,
        group_count: p.group_count,
        num_seeds: p.num_seeds,
        phase_order: p.phase_order,
        state: p.state,
        groups,
    })
}

/// Unwraps an `upsertPhase` mutation response into the phase it created or
/// edited (groups are not part of the payload).
pub fn extract_upsert_phase(response: UpsertPhase) -> Result<PhaseInfo, GgConversionError> {
    let p = response.upsert_phase.required("UpsertPhase", "upsertPhase")?;

    Ok(PhaseInfo {
        id: p.id.as_ref().and_then(parse_scalar_id).required("UpsertPhase", "upsertPhase.id")?,
        name: p.name,
        bracket_type: p.bracket_type,
        group_count: p.group_count,
        num_seeds: p.num_seeds,
        phase_order: p.phase_order,
        state: None,
        groups: Vec::new(),
    })
}

/// Unwraps a `deletePhase` response; a null flag counts as "not deleted".
pub fn extract_delete_phase(response: DeletePhase) -> bool {
    response.delete_phase.unwrap_or(false)
}

/// Unwraps an `updatePhaseSeeding` response into the phase's seed count
/// (the only field the mutation echoes back that is worth reporting).
pub fn extract_update_phase_seeding(response: UpdatePhaseSeeding) -> Result<Option<i32>, GgConversionError> {
    let phase = response.update_phase_seeding.required("UpdatePhaseSeeding", "updatePhaseSeeding")?;

    Ok(phase.num_seeds)
}

/// An entrant as seen from a seed or a standing: identity plus the tags and
/// user ids of the people behind it (one for singles, several for teams).
/// `user_ids` are the handles the registration mutations take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntrantRef {
    pub id: StartGgId,
    pub name: String,
    pub tags: Vec<String>,
    pub user_ids: Vec<StartGgId>,
}

fn entrant_ref(e: &entrant::Entrant) -> Option<EntrantRef> {
    let participants: Vec<&entrant::Participant> = e.participants.iter().flatten().flatten().collect();
    let tags = participants
        .iter()
        .filter_map(|p| {
            let tag = p.gamer_tag.clone()?;
            Some(match p.prefix.as_deref().filter(|prefix| !prefix.is_empty()) {
                Some(prefix) => format!("{prefix} | {tag}"),
                None => tag,
            })
        })
        .collect();
    let user_ids = participants
        .iter()
        .filter_map(|p| p.user.as_ref()?.id.as_ref())
        .filter_map(parse_scalar_id)
        .collect();

    Some(EntrantRef {
        id: e.id.as_ref().and_then(parse_scalar_id)?,
        name: e.name.clone()?,
        tags,
        user_ids,
    })
}

/// One seed of a phase. `entrant` is `None` for a bye or a placeholder seed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhaseSeed {
    pub id: StartGgId,
    pub seed_num: Option<i32>,
    pub is_bye: bool,
    pub entrant: Option<EntrantRef>,
}

/// Extracts one page of a phase's seeds plus the connection's total page
/// count. Errors when the phase is missing entirely (bad id). Suitable as the
/// `extract_page` argument to [`GGProvider::fetch_all_pages`](crate::provider).
pub fn extract_phase_seeds_page(response: &GetPhaseSeeds) -> Result<Page<PhaseSeed>, GgConversionError> {
    let seeds = response.phase.as_ref().required("GetPhaseSeeds", "phase")?.seeds.as_ref();

    let total_pages = seeds.and_then(|c| c.page_info.as_ref()).and_then(|pi| pi.total_pages).unwrap_or(1);
    let items = seeds
        .and_then(|c| c.nodes.as_ref())
        .map(|nodes| nodes.iter().flatten().filter_map(phase_seed).collect())
        .unwrap_or_default();

    Ok(Page { items, total_pages })
}

fn phase_seed(s: &get_phase_seeds::Seed) -> Option<PhaseSeed> {
    Some(PhaseSeed {
        id: s.id.as_ref().and_then(parse_scalar_id)?,
        seed_num: s.seed_num,
        is_bye: s.is_bye.unwrap_or(false),
        entrant: s.entrant.as_ref().and_then(entrant_ref),
    })
}

/// One row of an event's standings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventStanding {
    pub placement: i32,
    pub is_final: bool,
    pub entrant: EntrantRef,
}

/// Extracts one page of an event's standings plus the connection's total page
/// count. Errors when the event is missing entirely (bad id). Suitable as the
/// `extract_page` argument to [`GGProvider::fetch_all_pages`](crate::provider).
pub fn extract_event_standings_page(response: &GetEventStandings) -> Result<Page<EventStanding>, GgConversionError> {
    let standings = response.event.as_ref().required("GetEventStandings", "event")?.standings.as_ref();

    let total_pages = standings
        .and_then(|c| c.page_info.as_ref())
        .and_then(|pi| pi.total_pages)
        .unwrap_or(1);
    let items = standings
        .and_then(|c| c.nodes.as_ref())
        .map(|nodes| nodes.iter().flatten().filter_map(event_standing).collect())
        .unwrap_or_default();

    Ok(Page { items, total_pages })
}

fn event_standing(s: &get_event_standings::Standing) -> Option<EventStanding> {
    Some(EventStanding {
        placement: s.placement?,
        is_final: s.is_final.unwrap_or(false),
        entrant: s.entrant.as_ref().and_then(entrant_ref)?,
    })
}

/// Extracts one page of an event's entrants plus the connection's total page
/// count. Errors when the event is missing entirely (bad id). Suitable as the
/// `extract_page` argument to [`GGProvider::fetch_all_pages`](crate::provider).
pub fn extract_event_entrants_page(response: &GetEventEntrants) -> Result<Page<EntrantRef>, GgConversionError> {
    let entrants = response.event.as_ref().required("GetEventEntrants", "event")?.entrants.as_ref();

    let total_pages = entrants
        .and_then(|c| c.page_info.as_ref())
        .and_then(|pi| pi.total_pages)
        .unwrap_or(1);
    let items = entrants
        .and_then(|c| c.nodes.as_ref())
        .map(|nodes| nodes.iter().flatten().filter_map(entrant_ref).collect())
        .unwrap_or_default();

    Ok(Page { items, total_pages })
}

/// A user's public profile: the slug behind `start.gg/<slug>`, the tag they
/// currently play under, and the id of their player record. start.gg keys
/// accounts by user id and competitors by player id; a user has one player.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserProfile {
    pub id: StartGgId,
    pub slug: Option<String>,
    pub player_id: Option<StartGgId>,
    pub gamer_tag: Option<String>,
    pub prefix: Option<String>,
}

/// Unwraps a user-profile response; `None` when no such user exists.
pub fn extract_user_profile(response: GetUserProfile) -> Option<UserProfile> {
    let user = response.user?;
    let player = user.player;

    Some(UserProfile {
        id: user.id.as_ref().and_then(parse_scalar_id)?,
        slug: user.slug,
        player_id: player.as_ref().and_then(|p| p.id.as_ref()).and_then(parse_scalar_id),
        gamer_tag: player.as_ref().and_then(|p| p.gamer_tag.clone()),
        prefix: player.and_then(|p| p.prefix).filter(|prefix| !prefix.is_empty()),
    })
}

#[cfg(test)]
mod tests {
    use bracket_tools_startgg_schema::{
        enums::ActivityState,
        generate_registration_token as grt, get_event_structure as ges, get_games_for_set as gfs, get_participants_for_tournament as gpt,
        get_player_for_player_id as gp, get_sets_for_event as gse, get_tournament_for_id as gt, get_tournament_header as gth,
        get_tournaments_for_owner as gto, mark_set_called as msc, mark_set_in_progress as msip, register_for_tournament as rft,
        scalars::{Id, Timestamp},
    };

    use super::{
        extract_admin_participants_page, extract_admin_tournament, extract_event_sets_page, extract_event_structure,
        extract_mark_set_called, extract_mark_set_in_progress, extract_register_for_tournament, extract_registration_token,
        extract_tournament_header, extract_tournament_participants_page, extract_tournaments_page, tournament_name, GgConversionError,
        HydratedGgPlayer, HydratedGgSet, Matchup, PlayerQueryResult, SetMutationResult, SetQueryResult,
    };

    fn admin_event_node(id: &str) -> gpt::Event {
        gpt::Event {
            id: Some(Id::new(id)),
            slug: Some(format!("tournament/t/event/e{id}")),
            name: Some(format!("Event {id}")),
        }
    }

    fn admin_participant_node(tag: &str, user_id: Option<&str>, event_ids: &[&str]) -> Option<gpt::Participant> {
        Some(gpt::Participant {
            id: Some(Id::new("900")),
            gamer_tag: Some(tag.to_string()),
            prefix: Some(String::new()),
            checked_in: Some(false),
            verified: Some(true),
            user: user_id.map(|id| gpt::User {
                id: Some(Id::new(id)),
                slug: Some(format!("user/{id}")),
            }),
            events: Some(event_ids.iter().map(|id| Some(admin_event_node(id))).collect()),
        })
    }

    #[test]
    fn admin_roster_extraction() {
        let response = gpt::GetParticipantsForTournament {
            tournament: Some(gpt::Tournament {
                id: Some(Id::new("926703")),
                name: Some("FBR 100".to_string()),
                start_at: Some(Timestamp(1752130800)),
                events: Some(vec![Some(admin_event_node("11")), Some(admin_event_node("12"))]),
                participants: Some(gpt::ParticipantConnection {
                    page_info: Some(gpt::PageInfo { total_pages: Some(2) }),
                    nodes: Some(vec![
                        admin_participant_node("Zelda", Some("501"), &["11"]),
                        admin_participant_node("NoAccount", None, &[]),
                        None,
                    ]),
                }),
            }),
        };

        let header = extract_admin_tournament(&response).unwrap();
        assert_eq!(header.id, Some(926703));
        assert_eq!(header.start_at, Some(1752130800));
        assert_eq!(header.events.len(), 2);

        let page = extract_admin_participants_page(&response).unwrap();
        assert_eq!(page.total_pages, 2);
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].user_id, Some(501));
        assert_eq!(page.items[0].event_ids, vec![11]);
        assert!(page.items[0].prefix.is_none(), "empty prefix normalizes to None");
        assert_eq!(page.items[1].user_id, None);
    }

    #[test]
    fn admin_roster_missing_tournament_errors() {
        let response = gpt::GetParticipantsForTournament { tournament: None };

        assert!(matches!(
            extract_admin_participants_page(&response),
            Err(GgConversionError::MissingField { field: "tournament", .. })
        ));
    }

    #[test]
    fn registration_mutation_extraction() {
        let token = extract_registration_token(grt::GenerateRegistrationToken {
            generate_registration_token: Some("tok-123".to_string()),
        })
        .unwrap();
        assert_eq!(token, "tok-123");

        let registered = extract_register_for_tournament(rft::RegisterForTournament {
            register_for_tournament: Some(rft::Participant {
                id: Some(Id::new("900")),
                gamer_tag: Some("Zelda".to_string()),
            }),
        })
        .unwrap();
        assert_eq!(registered.id, Some(900));
        assert_eq!(registered.gamer_tag.as_deref(), Some("Zelda"));
    }

    #[test]
    fn tournament_header_extraction() {
        let response = gth::GetTournamentHeader {
            tournament: Some(gth::Tournament {
                id: Some(Id::new("926703")),
                name: Some("FBR 100".to_string()),
                slug: Some("tournament/french-bread-rumble-100".to_string()),
                start_at: Some(Timestamp(1752130800)),
                owner: Some(gth::User { id: Some(Id::new("777")) }),
            }),
        };

        let header = extract_tournament_header(response).unwrap();
        assert_eq!(header.id, Some(926703));
        assert_eq!(header.owner_id, Some(777));
        assert_eq!(header.start_at, Some(1752130800));

        assert!(extract_tournament_header(gth::GetTournamentHeader { tournament: None }).is_err());
    }

    #[test]
    fn tournaments_page_extraction() {
        let node = |id: &str, slug: &str| {
            Some(gto::Tournament {
                id: Some(Id::new(id)),
                name: Some(format!("T {id}")),
                slug: Some(format!("tournament/{slug}")),
                start_at: Some(Timestamp(1000)),
            })
        };
        let response = gto::GetTournamentsForOwner {
            tournaments: Some(gto::TournamentConnection {
                page_info: Some(gto::PageInfo { total_pages: Some(2) }),
                nodes: Some(vec![node("1", "fbr-99"), None, node("2", "fbr-100")]),
            }),
        };

        let page = extract_tournaments_page(&response).unwrap();
        assert_eq!(page.total_pages, 2);
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[1].slug, "tournament/fbr-100");

        // Nothing matched the filter: empty page, not an error.
        let empty = extract_tournaments_page(&gto::GetTournamentsForOwner { tournaments: None }).unwrap();
        assert!(empty.items.is_empty());
        assert_eq!(empty.total_pages, 1);
    }

    fn participant(id: &str) -> Option<gt::Participant> {
        Some(gt::Participant {
            player: Some(gt::Player {
                id: Some(cynic::Id::new(id)),
            }),
        })
    }

    #[test]
    fn tournament_page_extraction() {
        let response = gt::GetTournamentForId {
            tournament: Some(gt::Tournament {
                name: Some("Genesis 9".to_string()),
                participants: Some(gt::ParticipantConnection {
                    page_info: Some(gt::PageInfo { total_pages: Some(3) }),
                    nodes: Some(vec![participant("42"), participant("43")]),
                }),
            }),
        };

        assert_eq!(tournament_name(&response).unwrap(), "Genesis 9");

        let page = extract_tournament_participants_page(&response).unwrap();
        assert_eq!(page.items, vec![42, 43]);
        assert_eq!(page.total_pages, 3);
    }

    #[test]
    fn tournament_total_pages_defaults_to_one_without_page_info() {
        let response = gt::GetTournamentForId {
            tournament: Some(gt::Tournament {
                name: Some("Test".to_string()),
                participants: Some(gt::ParticipantConnection {
                    page_info: None,
                    nodes: Some(vec![]),
                }),
            }),
        };

        let page = extract_tournament_participants_page(&response).unwrap();
        assert!(page.items.is_empty());
        assert_eq!(page.total_pages, 1);
    }

    #[test]
    fn tournament_page_skips_invalid_ids() {
        let response = gt::GetTournamentForId {
            tournament: Some(gt::Tournament {
                name: Some("Test".to_string()),
                participants: Some(gt::ParticipantConnection {
                    page_info: None,
                    nodes: Some(vec![participant("not-a-number"), participant("42")]),
                }),
            }),
        };

        assert_eq!(extract_tournament_participants_page(&response).unwrap().items, vec![42]);
    }

    #[test]
    fn tournament_extraction_missing_tournament() {
        let response = gt::GetTournamentForId { tournament: None };

        for err in [
            extract_tournament_participants_page(&response).unwrap_err(),
            tournament_name(&response).unwrap_err(),
        ] {
            assert!(matches!(
                err,
                GgConversionError::MissingField {
                    entity: "GetTournamentForId",
                    ..
                }
            ));
        }
    }

    #[test]
    fn tournament_name_missing() {
        let response = gt::GetTournamentForId {
            tournament: Some(gt::Tournament {
                name: None,
                participants: None,
            }),
        };

        assert!(matches!(
            tournament_name(&response).unwrap_err(),
            GgConversionError::MissingField {
                entity: "Tournament",
                field: "name",
            }
        ));
    }

    #[test]
    fn player_conversion() {
        let response = gp::GetPlayerForPlayerId {
            player: Some(gp::Player {
                prefix: Some("TSM".to_string()),
                gamer_tag: Some("Tweek".to_string()),
            }),
        };

        let result = HydratedGgPlayer::try_from(PlayerQueryResult { id: 42, response }).unwrap();

        assert_eq!(result.id, 42);
        assert_eq!(result.gamer_tag, "Tweek");
        assert_eq!(result.prefix, Some("TSM".to_string()));
    }

    #[test]
    fn player_conversion_no_prefix() {
        let response = gp::GetPlayerForPlayerId {
            player: Some(gp::Player {
                prefix: None,
                gamer_tag: Some("MkLeo".to_string()),
            }),
        };

        let result = HydratedGgPlayer::try_from(PlayerQueryResult { id: 1, response }).unwrap();

        assert_eq!(result.gamer_tag, "MkLeo");
        assert!(result.prefix.is_none());
    }

    #[test]
    fn player_conversion_missing_player() {
        let response = gp::GetPlayerForPlayerId { player: None };
        let err = HydratedGgPlayer::try_from(PlayerQueryResult { id: 1, response }).unwrap_err();

        assert!(matches!(err, GgConversionError::MissingField { .. }));
    }

    #[test]
    fn set_conversion() {
        let response = gfs::GetGamesOfSet {
            set: Some(gfs::Set {
                games: Some(vec![Some(gfs::Game {
                    winner_id: Some(100),
                    selections: Some(vec![Some(gfs::GameSelection {
                        character: Some(gfs::Character {
                            id: Some(cynic::Id::new("500")),
                        }),
                    })]),
                })]),
                slots: Some(vec![Some(make_slot("100", "10", 3.0)), Some(make_slot("200", "20", 1.0))]),
            }),
        };

        let result = HydratedGgSet::try_from(SetQueryResult { id: 50, response }).unwrap();

        assert_eq!(result.id, 50);
        let Matchup::Singles { ref left, ref right } = result.matchup.expect("should have matchup");
        assert_eq!(left.entrant_id, 100);
        assert_eq!(left.player_id, 10);
        assert_eq!(left.score, Some(3.0));
        assert_eq!(right.entrant_id, 200);
        assert_eq!(right.player_id, 20);
        assert_eq!(right.score, Some(1.0));
        assert_eq!(result.games.len(), 1);
        assert_eq!(result.games[0].winner_id, Some(100));
        assert_eq!(result.games[0].selections[0].character_id, Some(500));
        assert!(result.completed_at.is_none());
        assert!(result.round.is_none());
    }

    #[test]
    fn set_conversion_missing_set() {
        let response = gfs::GetGamesOfSet { set: None };
        let err = HydratedGgSet::try_from(SetQueryResult { id: 50, response }).unwrap_err();

        assert!(matches!(err, GgConversionError::MissingField { .. }));
    }

    #[test]
    fn set_conversion_empty_games_and_slots() {
        let response = gfs::GetGamesOfSet {
            set: Some(gfs::Set { games: None, slots: None }),
        };

        let result = HydratedGgSet::try_from(SetQueryResult { id: 1, response }).unwrap();

        assert!(result.games.is_empty());
        assert!(result.matchup.is_none());
    }

    fn event_set(id: &str) -> Option<gse::Set> {
        Some(gse::Set {
            id: Some(Id::new(id)),
            state: Some(1),
            round: Some(1),
            identifier: Some("A".to_string()),
            full_round_text: Some("Winners Round 1".to_string()),
            started_at: None,
            completed_at: None,
            winner_id: None,
            has_placeholder: Some(false),
            phase_group: None,
            slots: None,
        })
    }

    fn sets_response(page_info: Option<gse::PageInfo>, nodes: Option<Vec<Option<gse::Set>>>) -> gse::GetSetsForEvent {
        gse::GetSetsForEvent {
            event: Some(gse::Event {
                sets: Some(gse::SetConnection { page_info, nodes }),
            }),
        }
    }

    #[test]
    fn event_sets_page_extraction() {
        let response = sets_response(
            Some(gse::PageInfo { total_pages: Some(4) }),
            Some(vec![event_set("1"), event_set("2")]),
        );

        let page = extract_event_sets_page(&response).unwrap();
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.total_pages, 4);
    }

    #[test]
    fn event_sets_page_defaults_to_one_page_without_page_info() {
        let page = extract_event_sets_page(&sets_response(None, None)).unwrap();
        assert!(page.items.is_empty());
        assert_eq!(page.total_pages, 1);
    }

    #[test]
    fn event_sets_page_missing_event() {
        let response = gse::GetSetsForEvent { event: None };

        assert!(matches!(
            extract_event_sets_page(&response).unwrap_err(),
            GgConversionError::MissingField {
                entity: "GetSetsForEvent",
                ..
            }
        ));
    }

    #[test]
    fn event_structure_extraction() {
        let response = ges::GetEventStructure {
            event: Some(ges::Event {
                id: Some(Id::new("100")),
                name: Some("Ultimate Singles".to_string()),
                state: Some(ActivityState::Active),
                start_at: Some(Timestamp(1751234567)),
                tournament: None,
                phases: None,
                phase_groups: None,
                num_entrants: Some(32),
            }),
        };

        let event = extract_event_structure(response).unwrap();
        assert_eq!(event.name.as_deref(), Some("Ultimate Singles"));
        assert_eq!(event.num_entrants, Some(32));
    }

    #[test]
    fn event_structure_missing_event() {
        let response = ges::GetEventStructure { event: None };

        assert!(matches!(
            extract_event_structure(response).unwrap_err(),
            GgConversionError::MissingField {
                entity: "GetEventStructure",
                ..
            }
        ));
    }

    #[test]
    fn mark_set_called_extraction() {
        let response = msc::MarkSetCalled {
            mark_set_called: Some(msc::Set {
                id: Some(Id::new("777")),
                state: Some(6),
                started_at: Some(Timestamp(1751234567)),
                completed_at: None,
            }),
        };

        let result = extract_mark_set_called(response).unwrap();
        assert_eq!(
            result,
            SetMutationResult {
                id: Some(777),
                state: Some(6),
                started_at: Some(Timestamp(1751234567)),
                completed_at: None,
            }
        );
    }

    #[test]
    fn mark_set_in_progress_extraction() {
        let response = msip::MarkSetInProgress {
            mark_set_in_progress: Some(msip::Set {
                id: Some(Id::new("888")),
                state: Some(2),
                started_at: None,
                completed_at: None,
            }),
        };

        let result = extract_mark_set_in_progress(response).unwrap();
        assert_eq!(result.id, Some(888));
        assert_eq!(result.state, Some(2));
    }

    #[test]
    fn mark_set_called_missing_payload() {
        let response = msc::MarkSetCalled { mark_set_called: None };

        assert!(matches!(
            extract_mark_set_called(response).unwrap_err(),
            GgConversionError::MissingField {
                entity: "MarkSetCalled",
                ..
            }
        ));
    }

    #[test]
    fn set_mutation_result_keeps_non_numeric_id_as_none() {
        let set = msc::Set {
            id: Some(Id::new("preview_123_45")),
            state: None,
            started_at: None,
            completed_at: None,
        };

        assert_eq!(SetMutationResult::from(set).id, None);
    }

    fn make_slot(entrant_id: &str, player_id: &str, score: f64) -> gfs::SetSlot {
        gfs::SetSlot {
            standing: Some(gfs::Standing {
                entrant: Some(gfs::Entrant {
                    id: Some(cynic::Id::new(entrant_id)),
                    participants: Some(vec![Some(gfs::Participant {
                        player: Some(gfs::Player {
                            id: Some(cynic::Id::new(player_id)),
                        }),
                    })]),
                }),
                stats: Some(gfs::StandingStats {
                    score: Some(gfs::Score { value: Some(score) }),
                }),
            }),
        }
    }
}
