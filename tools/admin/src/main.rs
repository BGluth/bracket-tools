//! `gg-admin` — start.gg tournament-admin desk tool (prototype).
//!
//! What the public API allows (and what it doesn't):
//! - `roster`: list a tournament's registered participants; `--unpaid` applies start.gg's server-side unpaid filter. The API exposes no way
//!   to *change* payment state — marking paid stays in the start.gg admin UI.
//! - `add`: register a start.gg user into events of a tournament via the registration-token flow. The public API completes this only for
//!   the token's OWN account (the invite token it mints for another user can't be redeemed by the admin — live-verified 2026-10-24); other
//!   players are printed as an Add-Attendee list for the admin UI. With `--web-session`, players new to the tournament are registered
//!   through start.gg's web-app API instead (see `web.rs`).
//! - `find`: fuzzy-search a player across a saved pool of tournaments (there is no global player search in the public API), ranked by match
//!   quality, then recency, then attendance. The pool lives in `~/.config/bracket-tools/find-pool.toml`, grows automatically with every
//!   tournament the tool touches, and `pool scan` adds a whole series (same owner, same slug stem) in one go. Past tournaments' rosters are
//!   cached on disk so repeated `find` runs stay off the network.
//! - `phases` / `phase` / `seed` / `standings` / `redemption`: bracket structure, seeding and the redemption-bracket fill (see
//!   `bracket.rs`). Events themselves cannot be created through the API.

mod bracket;
mod fuzzy;
mod store;
mod web;

use std::{
    cmp::Reverse,
    collections::{BTreeMap, HashMap, HashSet},
    env,
    io::{self, Write},
    path::{Path, PathBuf},
    str::FromStr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{anyhow, bail, Context, Result};
use bracket_tools_cache::null_storage::NullStorage;
use bracket_tools_startgg::{
    types::GGRestToken, AdminEvent, AdminParticipant, AdminTournament, GGProvider, StartGgId, TournamentSummary, UserProfile,
};
use chrono::DateTime;
use clap::{Parser, Subcommand};
use tokio::time::sleep;

use crate::{
    bracket::{run_phase_create, run_phase_delete, run_phase_set, run_phases, run_redemption, run_seed, run_standings, BracketKind},
    fuzzy::{best_tier, MatchTier},
    store::CachedRoster,
    web::{RegistrationSetup, WebPlayer, WebSession},
};

type Provider = GGProvider<NullStorage>;

/// Participant pages stay small: each node drags user + events subtrees along,
/// and start.gg rejects queries it deems too complex.
const ROSTER_PAGE_SIZE: i32 = 50;
const TOKEN_FALLBACK_PATHS: [&str; 2] = ["~/work/tokens/admin_gg.token", "~/work/tokens/scraper_gg.token"];
const WEB_SESSION_ENV: &str = "STARTGG_WEB_SESSION";
/// Web registrations go out one at a time with a gap, about as fast as an operator clicking through the Add Attendee dialog.
const WEB_REGISTRATION_PAUSE: Duration = Duration::from_millis(750);
const FIND_RESULT_CAP: usize = 15;
/// A tournament this far in the past no longer gains registrations, so its
/// cached roster is served without a refetch.
const ROSTER_FROZEN_AFTER_SECS: i64 = 2 * 24 * 3600;

#[derive(Parser)]
#[command(name = "gg-admin", version, about = "start.gg tournament-admin desk tool (prototype)")]
struct Cli {
    /// File containing the start.gg API token (admin rights needed for `add`
    /// and the --unpaid filter). Fallbacks: $STARTGG_TOKEN, then
    /// ~/work/tokens/admin_gg.token, then ~/work/tokens/scraper_gg.token.
    #[arg(long, global = true)]
    token_file: Option<PathBuf>,

    /// File holding your start.gg browser session: the value of the `Cookie`
    /// header your browser sends to www.start.gg. With it, `add` registers
    /// players who are new to the tournament through start.gg's web-app API,
    /// the one the admin UI uses. Fallback: the path in $STARTGG_WEB_SESSION.
    #[arg(long, global = true)]
    web_session: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List a tournament's registered participants (admin roster view)
    Roster {
        /// Tournament: slug, `tournament/slug`, or a start.gg URL
        tournament: String,
        /// Only participants start.gg reports as unpaid (server-side filter)
        #[arg(long)]
        unpaid: bool,
        /// Only participants registered in this event (name, slug, or numeric id)
        #[arg(long)]
        event: Option<String>,
    },
    /// Add players to events of a tournament (e.g. a redemption bracket)
    Add {
        /// Tournament: slug, `tournament/slug`, or a start.gg URL
        tournament: String,
        /// Who to add — fuzzy tag/prefix searches over the tournament's own
        /// participants (or numeric user/participant ids)
        queries: Vec<String>,
        /// Target event (repeatable; name, slug, or numeric id)
        #[arg(long, required = true)]
        event: Vec<String>,
        /// Skip the search and use these start.gg user ids directly
        /// (repeatable; e.g. from `find`)
        #[arg(long)]
        user_id: Vec<u64>,
        /// Register them with the venue and event fees unpaid (web session only)
        #[arg(long)]
        unpaid: bool,
        /// Show the plan and stop
        #[arg(long)]
        dry_run: bool,
        /// Don't ask for confirmation
        #[arg(long)]
        yes: bool,
    },
    /// Show an event's bracket structure (phases and their groups)
    Phases {
        /// Tournament: slug, `tournament/slug`, or a start.gg URL
        tournament: String,
        /// Only this event (name, slug, or numeric id); default: all events
        #[arg(long)]
        event: Option<String>,
    },
    /// Create, reshape, or delete a phase of an event
    Phase {
        #[command(subcommand)]
        action: PhaseAction,
    },
    /// Rewrite a phase's seeding from an ordered player list (best first)
    Seed {
        /// Tournament: slug, `tournament/slug`, or a start.gg URL
        tournament: String,
        /// Players best-first: tags, entrant names, or user ids. Entrants
        /// left out keep their relative order behind the listed ones.
        order: Vec<String>,
        /// Event (name, slug, or numeric id)
        #[arg(long)]
        event: String,
        /// Phase (name or numeric id); default: the first phase
        #[arg(long)]
        phase: Option<String>,
        /// Show the plan and stop
        #[arg(long)]
        dry_run: bool,
        /// Don't ask for confirmation
        #[arg(long)]
        yes: bool,
    },
    /// Show an event's standings
    Standings {
        /// Tournament: slug, `tournament/slug`, or a start.gg URL
        tournament: String,
        /// Event (name, slug, or numeric id)
        #[arg(long)]
        event: String,
    },
    /// Register everyone who placed at or below a cutoff in one event into
    /// another (the redemption bracket, created beforehand in the start.gg UI)
    Redemption {
        /// Tournament: slug, `tournament/slug`, or a start.gg URL
        tournament: String,
        /// The finished event whose standings decide eligibility
        #[arg(long)]
        from: String,
        /// The redemption event to register into
        #[arg(long)]
        to: String,
        /// Everyone who placed here or lower is eligible (e.g. 5 = 5th and below)
        #[arg(long)]
        place: i32,
        /// Show the plan and stop
        #[arg(long)]
        dry_run: bool,
        /// Don't ask for confirmation
        #[arg(long)]
        yes: bool,
    },
    /// Fuzzy-find a player across the saved pool of tournaments
    Find {
        /// Tag, prefix, or numeric user id to search for
        query: String,
        /// Extra tournaments beyond the saved pool (repeatable; remembered)
        #[arg(long = "tournament")]
        tournaments: Vec<String>,
        /// Ignore cached rosters and refetch everything live
        #[arg(long)]
        refresh: bool,
    },
    /// Manage the saved search pool that `find` uses by default
    Pool {
        #[command(subcommand)]
        action: PoolAction,
    },
}

#[derive(Subcommand)]
enum PoolAction {
    /// Show the saved pool
    List,
    /// Add tournaments to the pool
    Add {
        #[arg(required = true)]
        tournaments: Vec<String>,
    },
    /// Remove tournaments from the pool
    Remove {
        #[arg(required = true)]
        tournaments: Vec<String>,
    },
    /// Discover a whole series (same owner + same slug stem) and add it
    Scan {
        /// Seed tournament — any tournament of the series
        tournament: Option<String>,
        /// Add all of the owner's tournaments, not just the seed's series
        #[arg(long)]
        all: bool,
        /// Add every tournament your token administers instead (no seed needed)
        #[arg(long, conflicts_with_all = ["tournament", "all"])]
        mine: bool,
    },
}

#[derive(Subcommand)]
enum PhaseAction {
    /// Add a phase to an event
    Create {
        /// Tournament: slug, `tournament/slug`, or a start.gg URL
        tournament: String,
        /// Event (name, slug, or numeric id)
        #[arg(long)]
        event: String,
        /// Phase name, e.g. "Bracket" or "Top 8"
        #[arg(long)]
        name: String,
        /// Bracket format
        #[arg(long, value_enum)]
        bracket: BracketKind,
        /// Pool count (formats that support pools)
        #[arg(long)]
        groups: Option<i32>,
    },
    /// Change a phase's name, bracket format and/or pool count
    Set {
        /// Tournament: slug, `tournament/slug`, or a start.gg URL
        tournament: String,
        /// Event (name, slug, or numeric id)
        #[arg(long)]
        event: String,
        /// Phase (name or numeric id)
        #[arg(long)]
        phase: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long, value_enum)]
        bracket: Option<BracketKind>,
        #[arg(long)]
        groups: Option<i32>,
        /// Don't ask for confirmation
        #[arg(long)]
        yes: bool,
    },
    /// Delete a phase
    Delete {
        /// Tournament: slug, `tournament/slug`, or a start.gg URL
        tournament: String,
        /// Event (name, slug, or numeric id)
        #[arg(long)]
        event: String,
        /// Phase (name or numeric id)
        #[arg(long)]
        phase: String,
        /// Don't ask for confirmation
        #[arg(long)]
        yes: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let token = resolve_token(cli.token_file.as_deref())?;
    let provider = GGProvider::builder(token).page_size(ROSTER_PAGE_SIZE).build()?;
    let web = resolve_web_session(cli.web_session.as_deref())?;

    match cli.command {
        Command::Roster { tournament, unpaid, event } => run_roster(&provider, &tournament, unpaid, event.as_deref()).await,
        Command::Add {
            tournament,
            queries,
            event,
            user_id,
            unpaid,
            dry_run,
            yes,
        } => {
            let options = RegisterOptions {
                web: web.as_ref(),
                paid: !unpaid,
                dry_run,
                yes,
            };
            run_add(&provider, &tournament, &queries, &event, &user_id, &options).await
        }
        Command::Find {
            query,
            tournaments,
            refresh,
        } => run_find(&provider, &query, &tournaments, refresh).await,
        Command::Pool { action } => match action {
            PoolAction::List => run_pool_list(),
            PoolAction::Add { tournaments } => run_pool_add(&tournaments),
            PoolAction::Remove { tournaments } => run_pool_remove(&tournaments),
            PoolAction::Scan { tournament, all, mine } => run_pool_scan(&provider, tournament.as_deref(), all, mine).await,
        },
        Command::Phases { tournament, event } => run_phases(&provider, &tournament, event.as_deref()).await,
        Command::Phase { action } => match action {
            PhaseAction::Create {
                tournament,
                event,
                name,
                bracket,
                groups,
            } => run_phase_create(&provider, &tournament, &event, &name, bracket, groups).await,
            PhaseAction::Set {
                tournament,
                event,
                phase,
                name,
                bracket,
                groups,
                yes,
            } => run_phase_set(&provider, &tournament, &event, &phase, name.as_deref(), bracket, groups, yes).await,
            PhaseAction::Delete {
                tournament,
                event,
                phase,
                yes,
            } => run_phase_delete(&provider, &tournament, &event, &phase, yes).await,
        },
        Command::Seed {
            tournament,
            order,
            event,
            phase,
            dry_run,
            yes,
        } => run_seed(&provider, &tournament, &event, phase.as_deref(), &order, dry_run, yes).await,
        Command::Standings { tournament, event } => run_standings(&provider, &tournament, &event).await,
        Command::Redemption {
            tournament,
            from,
            to,
            place,
            dry_run,
            yes,
        } => {
            let options = RegisterOptions {
                web: web.as_ref(),
                paid: true,
                dry_run,
                yes,
            };
            run_redemption(&provider, &tournament, &from, &to, place, &options).await
        }
    }
}

async fn run_roster(provider: &Provider, tournament: &str, unpaid: bool, event_filter: Option<&str>) -> Result<()> {
    let slug = normalize_tournament_slug(tournament);
    let (header, participants) = provider.fetch_tournament_admin(&slug, unpaid).await?;
    remember_in_pool(&bare_slug(tournament));
    if !unpaid {
        // Never cache a filtered roster — the cache stands in for the full list.
        cache_roster(&bare_slug(tournament), &header, &participants);
    }

    print_header(&header, &slug);

    let shown: Vec<&AdminParticipant> = match event_filter {
        Some(needle) => {
            let target = resolve_event(&header.events, needle)?;
            println!("filter: {}", event_label(target));
            participants.iter().filter(|p| p.event_ids.contains(&target.id)).collect()
        }
        None => participants.iter().collect(),
    };

    let filter_note = if unpaid { " (unpaid filter)" } else { "" };
    println!("participants{filter_note}: {}", shown.len());

    let tag_width = shown.iter().map(|p| display_tag(p).chars().count()).max().unwrap_or(3).max(3);
    for p in &shown {
        let events = p
            .event_ids
            .iter()
            .map(|id| event_name_by_id(&header, *id))
            .collect::<Vec<_>>()
            .join(", ");
        println!(
            "  {:<tag_width$}  user {:<10}  {}{}{}",
            display_tag(p),
            p.user_id.map_or_else(|| "-".to_string(), |id| id.to_string()),
            if p.checked_in { "[in] " } else { "     " },
            if p.verified { "" } else { "[unverified] " },
            events,
        );
    }

    Ok(())
}

/// A tournament fetched live: pinned slug, header, full roster. Every fetch
/// also remembers the tournament in the find pool and refreshes its roster
/// cache.
async fn fetch_tournament(provider: &Provider, tournament: &str) -> Result<(String, AdminTournament, Vec<AdminParticipant>)> {
    let slug = normalize_tournament_slug(tournament);
    let (header, participants) = provider.fetch_tournament_admin(&slug, false).await?;
    remember_in_pool(&bare_slug(tournament));
    cache_roster(&bare_slug(tournament), &header, &participants);

    Ok((slug, header, participants))
}

/// One player to register: the user id the public API takes, how to show
/// them, and whether they are already an attendee of the tournament.
struct AddCandidate {
    user_id: StartGgId,
    label: String,
    attending: bool,
}

/// One registration to perform: the candidate and the target events they are
/// not in yet.
type Registration = (AddCandidate, Vec<StartGgId>);

/// The operator's choices for one registration run.
struct RegisterOptions<'a> {
    /// Registers players new to the tournament; without it they are listed
    /// for the admin UI.
    web: Option<&'a WebSession>,
    /// Whether a web registration marks the venue and event fees paid.
    paid: bool,
    dry_run: bool,
    yes: bool,
}

/// Where each planned registration can be carried out.
#[derive(Default)]
struct RoutedRegistrations {
    /// The token's own account, which the public API registers.
    own: Vec<Registration>,
    /// Players new to the tournament, when a web session is at hand.
    web: Vec<Registration>,
    /// Everyone else: the operator adds them in the admin UI.
    admin_ui: Vec<Registration>,
}

/// The web registrations of one run: the tournament's setup, and each
/// registration with the player record it names.
struct WebPlan {
    tournament_id: StartGgId,
    setup: RegistrationSetup,
    players: Vec<(Registration, WebPlayer)>,
}

async fn run_add(
    provider: &Provider,
    tournament: &str,
    queries: &[String],
    events: &[String],
    user_ids: &[u64],
    options: &RegisterOptions<'_>,
) -> Result<()> {
    if queries.is_empty() && user_ids.is_empty() {
        bail!("give tags to search for and/or --user-id values (see `gg-admin find`)");
    }
    let (slug, header, participants) = fetch_tournament(provider, tournament).await?;
    let targets = events
        .iter()
        .map(|needle| resolve_event(&header.events, needle))
        .collect::<Result<Vec<_>>>()?;

    let mut candidates = Vec::new();
    for id in user_ids {
        // An outsider's tag comes from their profile, so the operator can
        // recognise who is about to be added (or find them in the admin UI).
        let attendee = participants.iter().find(|p| p.user_id == Some(*id));
        let label = match attendee {
            Some(known) => display_tag(known),
            None => provider
                .fetch_user_profile(*id)
                .await?
                .map_or_else(|| format!("user {id} (no such start.gg user)"), |profile| profile_label(&profile)),
        };
        candidates.push(AddCandidate {
            user_id: *id,
            label,
            attending: attendee.is_some(),
        });
    }
    for query in queries {
        let found = resolve_participant(&participants, query)?;
        let user_id = found.user_id.ok_or_else(|| {
            anyhow!(
                "{} has no start.gg user account; the API can only register real accounts",
                display_tag(found)
            )
        })?;
        candidates.push(AddCandidate {
            user_id,
            label: display_tag(found),
            attending: true,
        });
    }

    register_candidates(provider, &slug, &header, candidates, &targets, options).await
}

/// The shared write path of `add` and `redemption`: skips candidates already
/// entered, shows the plan, confirms once, registers, then re-reads each
/// event's entrants so the operator sees what landed.
///
/// The public API completes a registration only for the token's own account.
/// `generateRegistrationToken` mints an invite for another user, but
/// `registerForTournament` looks that token up under the *calling* user, so
/// redeeming someone else's answers "RegistrationToken not found" (live-
/// verified 2026-10-24). Other players are therefore listed for the admin
/// UI's Add Attendee rather than attempted, unless a web session is given:
/// that registers the ones who are new to the tournament, the one case the
/// Add Attendee dialog's request is known to cover.
async fn register_candidates(
    provider: &Provider,
    slug: &str,
    header: &AdminTournament,
    candidates: Vec<AddCandidate>,
    targets: &[&AdminEvent],
    options: &RegisterOptions<'_>,
) -> Result<()> {
    let entered = entered_user_ids(provider, targets.iter().map(|e| e.id)).await?;
    let mut plan: Vec<Registration> = Vec::new();
    for candidate in candidates {
        let to_add: Vec<StartGgId> = targets
            .iter()
            .filter(|e| !entered[&e.id].contains(&candidate.user_id))
            .map(|e| e.id)
            .collect();
        if to_add.is_empty() {
            println!("already registered: {} — skipping", candidate.label);
        } else {
            plan.push((candidate, to_add));
        }
    }
    if plan.is_empty() {
        println!("nothing to do.");
        return Ok(());
    }

    let me = current_user(provider, header).await?;
    let routed = route_registrations(plan, me, options.web.is_some());
    print_admin_ui_list(header, &routed.admin_ui, options.web.is_some());
    let web_plan = match options.web {
        Some(web) if !routed.web.is_empty() => Some(prepare_web_plan(provider, web, header, routed.web).await?),
        _ => None,
    };
    let web_players = web_plan.as_ref().map_or(&[][..], |plan| plan.players.as_slice());
    if routed.own.is_empty() && web_players.is_empty() {
        return Ok(());
    }

    println!("plan: on {}:", header.name.as_deref().unwrap_or(slug));
    for (candidate, to_add) in &routed.own {
        println!(
            "  + {} (user {}) -> {}",
            candidate.label,
            candidate.user_id,
            event_names(header, to_add)
        );
    }
    if let Some(plan) = &web_plan {
        print_web_plan(header, plan, options.paid);
    }
    if options.dry_run {
        println!("dry run: nothing written.");
        return Ok(());
    }
    let count = routed.own.len() + web_players.len();
    if !options.yes && !confirm(&format!("register {count} player(s)?"))? {
        println!("aborted.");
        return Ok(());
    }

    let mut failures = register_own_account(provider, &routed.own).await;
    if let (Some(web), Some(plan)) = (options.web, &web_plan) {
        failures += register_through_web(web, plan, options.paid).await;
    }

    let written: Vec<&Registration> = routed
        .own
        .iter()
        .chain(web_players.iter().map(|(registration, _)| registration))
        .collect();
    verify_registrations(provider, header, &written).await?;
    if failures > 0 {
        bail!("{failures} registration(s) failed — see above");
    }

    Ok(())
}

/// Sorts the plan by who can carry each registration out: the public API
/// (the token's own account), the web session (players new to the
/// tournament), or the operator in the admin UI.
fn route_registrations(plan: Vec<Registration>, me: Option<StartGgId>, web_session: bool) -> RoutedRegistrations {
    let mut routed = RoutedRegistrations::default();
    for registration in plan {
        let candidate = &registration.0;
        let route = if Some(candidate.user_id) == me {
            &mut routed.own
        } else if web_session && !candidate.attending {
            &mut routed.web
        } else {
            &mut routed.admin_ui
        };
        route.push(registration);
    }

    routed
}

fn print_admin_ui_list(header: &AdminTournament, registrations: &[Registration], web_session: bool) {
    if registrations.is_empty() {
        return;
    }
    if web_session {
        println!(
            "needs the start.gg admin UI (Attendees -> the attendee -> events) — already attending; the web session only registers \
             players new to the tournament:"
        );
    } else {
        println!(
            "needs the start.gg admin UI (Attendees -> Add attendee) — the public API only registers the token's own account \
             (--web-session registers players new to the tournament from here):"
        );
    }
    for (candidate, to_add) in registrations {
        println!(
            "  * {} (user {}) -> {}",
            candidate.label,
            candidate.user_id,
            event_names(header, to_add)
        );
    }
}

/// Loads everything the web registrations need before anything is written,
/// so the plan shows the exact player records: the tournament's pass and
/// phases, and each candidate's player. These reads work without a valid
/// session, so a dry run does not prove the cookie is still good.
async fn prepare_web_plan(
    provider: &Provider,
    web: &WebSession,
    header: &AdminTournament,
    registrations: Vec<Registration>,
) -> Result<WebPlan> {
    let tournament_id = header
        .id
        .ok_or_else(|| anyhow!("the tournament's id is unknown, so the web session cannot register into it"))?;
    let setup = web.registration_setup(tournament_id).await?;

    let mut players = Vec::new();
    for registration in registrations {
        let (candidate, to_add) = &registration;
        if let Some(event_id) = to_add.iter().find(|id| setup.first_phase(**id).is_none()) {
            bail!(
                "{} has no phase yet; create one before registering players into it",
                event_name_by_id(header, *event_id)
            );
        }
        let profile = provider
            .fetch_user_profile(candidate.user_id)
            .await?
            .ok_or_else(|| anyhow!("{}: no such start.gg user", candidate.label))?;
        let player = web_player(profile)
            .ok_or_else(|| anyhow!("{} (user {}) has no player record to register", candidate.label, candidate.user_id))?;
        players.push((registration, player));
    }

    Ok(WebPlan {
        tournament_id,
        setup,
        players,
    })
}

/// The player record behind an account: the web registration names the
/// player, not the user.
fn web_player(profile: UserProfile) -> Option<WebPlayer> {
    Some(WebPlayer {
        id: profile.player_id?,
        gamer_tag: profile.gamer_tag?,
        prefix: profile.prefix,
    })
}

fn print_web_plan(header: &AdminTournament, plan: &WebPlan, paid: bool) {
    let payment = if paid { "paid" } else { "unpaid" };
    for ((candidate, to_add), player) in &plan.players {
        let placements: Vec<String> = to_add
            .iter()
            .map(|event_id| {
                let phase = plan.setup.first_phase(*event_id).map_or_else(
                    || "?".to_string(),
                    |phase| phase.name.clone().unwrap_or_else(|| phase.id.to_string()),
                );
                format!("{} [{phase}]", event_name_by_id(header, *event_id))
            })
            .collect();
        println!(
            "  + {} (user {}, player {}) -> {}, {payment} — web session",
            candidate.label,
            candidate.user_id,
            player.id,
            placements.join(", ")
        );
    }
}

/// Registers the token's own account through the public API; returns how
/// many registrations failed.
async fn register_own_account(provider: &Provider, own: &[Registration]) -> usize {
    let mut failures = 0;
    for (candidate, to_add) in own {
        match provider.admin_register_user(candidate.user_id, to_add).await {
            Ok(registered) => println!(
                "  ok    {} -> participant {} ({})",
                candidate.label,
                registered.id.map_or_else(|| "?".to_string(), |id| id.to_string()),
                registered.gamer_tag.as_deref().unwrap_or("?"),
            ),
            Err(err) => {
                failures += 1;
                println!("  FAIL  {}: {err}", candidate.label);
            }
        }
    }

    failures
}

/// Sends the web registrations one at a time; returns how many start.gg
/// reported an error for. "sent" is not "landed": the reply carries no
/// result either way, so the entrant re-read that follows is the check.
async fn register_through_web(web: &WebSession, plan: &WebPlan, paid: bool) -> usize {
    let mut failures = 0;
    for (index, ((candidate, to_add), player)) in plan.players.iter().enumerate() {
        if index > 0 {
            sleep(WEB_REGISTRATION_PAUSE).await;
        }
        match web.register_player(plan.tournament_id, &plan.setup, player, to_add, paid).await {
            Ok(()) => println!("  sent  {}", candidate.label),
            Err(err) => {
                failures += 1;
                println!("  FAIL  {}: {err:#}", candidate.label);
            }
        }
    }

    failures
}

/// Re-reads the target events' entrants so the operator sees which writes
/// landed (entrants are immediate; the participant roster lags by minutes).
async fn verify_registrations(provider: &Provider, header: &AdminTournament, plan: &[&Registration]) -> Result<()> {
    let event_ids: HashSet<StartGgId> = plan.iter().flat_map(|(_, ids)| ids.iter().copied()).collect();
    let entered = entered_user_ids(provider, event_ids.into_iter()).await?;

    for (candidate, expected) in plan {
        let (landed, missing): (Vec<StartGgId>, Vec<StartGgId>) = expected.iter().partition(|id| entered[id].contains(&candidate.user_id));
        if missing.is_empty() {
            println!("confirmed: {} is in: {}", candidate.label, event_names(header, &landed));
        } else {
            println!(
                "warning: {} — not yet listed in: {}; check the attendee page",
                candidate.label,
                event_names(header, &missing)
            );
        }
    }

    Ok(())
}

/// The user ids currently entered in each event, keyed by event id.
async fn entered_user_ids(
    provider: &Provider,
    event_ids: impl Iterator<Item = StartGgId>,
) -> Result<HashMap<StartGgId, HashSet<StartGgId>>> {
    let mut entered = HashMap::new();
    for event_id in event_ids {
        let users = provider
            .fetch_event_entrants(event_id)
            .await?
            .into_iter()
            .flat_map(|e| e.user_ids)
            .collect();
        entered.insert(event_id, users);
    }

    Ok(entered)
}

/// The token's own user id (the one account the API can register), via the
/// admin probe; `None` when the tournament id is unknown.
async fn current_user(provider: &Provider, header: &AdminTournament) -> Result<Option<StartGgId>> {
    let Some(tournament_id) = header.id else {
        return Ok(None);
    };

    Ok(provider.fetch_admin_probe(tournament_id).await?.current_user)
}

fn event_names(header: &AdminTournament, ids: &[StartGgId]) -> String {
    ids.iter().map(|id| event_name_by_id(header, *id)).collect::<Vec<_>>().join(", ")
}

/// One person across the whole search pool, merged by user id.
#[derive(Default)]
struct PoolEntry {
    display: String,
    tags: Vec<String>,
    user_id: Option<u64>,
    appearances: usize,
    /// `(start_at, tournament name)` of the most recent appearance.
    last_seen: Option<(i64, String)>,
}

impl PoolEntry {
    fn absorb(&mut self, p: &AdminParticipant, start_at: Option<i64>, tournament: &str) {
        self.appearances += 1;
        self.tags.push(p.gamer_tag.clone());
        if let Some(prefix) = &p.prefix {
            self.tags.push(format!("{prefix} {}", p.gamer_tag));
        }

        let start_at = start_at.unwrap_or(0);
        if self.last_seen.as_ref().is_none_or(|(seen, _)| start_at >= *seen) {
            self.last_seen = Some((start_at, tournament.to_string()));
            self.display = display_tag(p);
        }
        self.user_id = self.user_id.or(p.user_id);
    }
}

async fn run_find(provider: &Provider, query: &str, tournaments: &[String], refresh: bool) -> Result<()> {
    let mut slugs = store::load_pool()?.tournaments;
    for tournament in tournaments {
        let bare = bare_slug(tournament);
        if !slugs.contains(&bare) {
            slugs.push(bare.clone());
        }
        remember_in_pool(&bare);
    }
    if slugs.is_empty() {
        bail!("the search pool is empty: pass --tournament, or seed it with `gg-admin pool add/scan`");
    }

    let mut entries: BTreeMap<String, PoolEntry> = BTreeMap::new();
    let mut skipped = Vec::new();
    for bare in &slugs {
        let (header, participants, from_cache) = match roster_cached_or_live(provider, bare, refresh).await {
            Ok(fetched) => fetched,
            Err(err) => {
                skipped.push(format!("{bare}: {err}"));
                continue;
            }
        };
        let name = header.name.clone().unwrap_or_else(|| bare.clone());
        let source = if from_cache { "cached" } else { "live" };
        println!("pool: {name} — {} participants ({source})", participants.len());

        for p in &participants {
            let key = p
                .user_id
                .map_or_else(|| format!("tag:{}", p.gamer_tag.to_lowercase()), |id| format!("user:{id}"));
            entries.entry(key).or_default().absorb(p, header.start_at, &name);
        }
    }
    for line in &skipped {
        println!("warning: skipped {line}");
    }

    let queried_id = query.parse::<u64>().ok();
    let mut ranked: Vec<(&PoolEntry, MatchTier)> = entries
        .values()
        .filter_map(|entry| {
            let tier = if queried_id.is_some() && queried_id == entry.user_id {
                Some(MatchTier::Exact)
            } else {
                best_tier(query, entry.tags.iter().map(String::as_str))
            };
            tier.map(|t| (entry, t))
        })
        .collect();
    ranked.sort_by(|(a, tier_a), (b, tier_b)| {
        tier_b
            .cmp(tier_a)
            .then_with(|| b.last_seen.cmp(&a.last_seen))
            .then_with(|| b.appearances.cmp(&a.appearances))
            .then_with(|| a.display.cmp(&b.display))
    });

    if ranked.is_empty() {
        println!("no matches for `{query}` in this pool.");
        return Ok(());
    }

    let total = ranked.len();
    ranked.truncate(FIND_RESULT_CAP);
    println!("\nmatches for `{query}` ({} of {total} shown):", ranked.len());

    let tag_width = ranked.iter().map(|(e, _)| e.display.chars().count()).max().unwrap_or(3).max(3);
    for (entry, tier) in &ranked {
        let (last_at, last_name) = entry.last_seen.clone().unwrap_or((0, "?".to_string()));
        let user = entry
            .user_id
            .map_or_else(|| "-  (no account: can't add)".to_string(), |id| id.to_string());
        println!(
            "  {:<7} {:<tag_width$}  user {:<10}  seen {}x  last {} @ {last_name}",
            tier.label(),
            entry.display,
            user,
            entry.appearances,
            format_date(Some(last_at)),
        );
    }
    println!("\nadd with: gg-admin add <tournament> --user-id <id> --event <event>");

    Ok(())
}

fn run_pool_list() -> Result<()> {
    let pool = store::load_pool()?;
    if pool.tournaments.is_empty() {
        println!("pool is empty — seed it with `gg-admin pool add <t>` or `gg-admin pool scan <t>`");
        return Ok(());
    }

    println!(
        "search pool ({} tournaments) — {}",
        pool.tournaments.len(),
        store::pool_path().display()
    );
    for bare in &pool.tournaments {
        match store::load_cached_roster(bare) {
            Some(cached) => println!(
                "  {bare:<44} {}  {:>4} players  {}",
                format_date(cached.header.start_at),
                cached.participants.len(),
                cached.header.name.as_deref().unwrap_or(""),
            ),
            None => println!("  {bare:<44} (roster not yet fetched)"),
        }
    }

    Ok(())
}

fn run_pool_add(tournaments: &[String]) -> Result<()> {
    let mut pool = store::load_pool()?;
    for tournament in tournaments {
        let bare = bare_slug(tournament);
        let note = if pool.add(&bare) { "added" } else { "already present" };
        println!("  {bare}: {note}");
    }
    store::save_pool(&pool)?;
    println!("pool: {} tournaments", pool.tournaments.len());

    Ok(())
}

fn run_pool_remove(tournaments: &[String]) -> Result<()> {
    let mut pool = store::load_pool()?;
    for tournament in tournaments {
        let bare = bare_slug(tournament);
        let note = if pool.remove(&bare) { "removed" } else { "was not in the pool" };
        println!("  {bare}: {note}");
    }
    store::save_pool(&pool)?;
    println!("pool: {} tournaments", pool.tournaments.len());

    Ok(())
}

/// Discovers series siblings (same owner, same slug stem — `fbr-99`/`fbr-100`)
/// or, with `--mine`, every tournament the token administers, and adds the
/// unique ones to the pool.
async fn run_pool_scan(provider: &Provider, seed: Option<&str>, all: bool, mine: bool) -> Result<()> {
    let mut found: Vec<TournamentSummary> = if mine {
        provider.fetch_my_admin_tournaments().await?
    } else {
        let seed = seed.ok_or_else(|| anyhow!("give a seed tournament, or pass --mine"))?;
        let header = provider.fetch_tournament_header(&normalize_tournament_slug(seed)).await?;
        let owner = header
            .owner_id
            .ok_or_else(|| anyhow!("couldn't determine the tournament's owner"))?;
        let mut owned = provider.fetch_tournaments_by_owner(owner).await?;
        if !all {
            let stem = series_stem(&bare_slug(seed)).to_string();
            owned.retain(|t| series_stem(&bare_slug(&t.slug)) == stem);
        }
        owned
    };

    if found.is_empty() {
        println!("no tournaments found (an unlisted/private series may hide from the tournaments query).");
        return Ok(());
    }
    found.sort_by_key(|t| Reverse(t.start_at));

    let mut pool = store::load_pool()?;
    let mut added = 0;
    for tournament in &found {
        let bare = bare_slug(&tournament.slug);
        if pool.add(&bare) {
            added += 1;
            println!(
                "  + {}  {}",
                format_date(tournament.start_at),
                tournament.name.as_deref().unwrap_or(&bare)
            );
        }
    }
    store::save_pool(&pool)?;
    println!(
        "pool: {added} added, {} already present — {} total",
        found.len() - added,
        pool.tournaments.len()
    );

    Ok(())
}

/// Serves a cached roster when the tournament is safely in the past,
/// otherwise fetches live (and refreshes the cache). The bool reports
/// whether the cache answered.
async fn roster_cached_or_live(provider: &Provider, bare: &str, refresh: bool) -> Result<(AdminTournament, Vec<AdminParticipant>, bool)> {
    if !refresh {
        if let Some(cached) = store::load_cached_roster(bare) {
            if cache_usable(cached.header.start_at, now_secs()) {
                return Ok((cached.header, cached.participants, true));
            }
        }
    }

    let (header, participants) = provider.fetch_tournament_admin(&format!("tournament/{bare}"), false).await?;
    cache_roster(bare, &header, &participants);

    Ok((header, participants, false))
}

fn cache_roster(bare: &str, header: &AdminTournament, participants: &[AdminParticipant]) {
    store::save_cached_roster(
        bare,
        &CachedRoster {
            header: header.clone(),
            participants: participants.to_vec(),
            fetched_at: now_secs(),
        },
    );
}

/// A roster is frozen once its tournament is comfortably in the past; recent
/// or upcoming tournaments still gain registrations, so they refetch live.
fn cache_usable(start_at: Option<i64>, now: i64) -> bool {
    start_at.is_some_and(|start| now - start > ROSTER_FROZEN_AFTER_SECS)
}

/// Best-effort pool bookkeeping — must never break the command that ran.
fn remember_in_pool(bare: &str) {
    let Ok(mut pool) = store::load_pool() else { return };
    if pool.add(bare) && store::save_pool(&pool).is_ok() {
        println!("pool: remembered {bare} (see `gg-admin pool list`)");
    }
}

fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn print_header(header: &AdminTournament, slug: &str) {
    println!(
        "{} ({slug}) — {}",
        header.name.as_deref().unwrap_or("?"),
        format_date(header.start_at),
    );
    println!("events:");
    for event in &header.events {
        println!("  {:>10}  {}", event.id, event_label(event));
    }
}

/// Resolves a user-supplied event needle (numeric id, slug fragment, or name
/// fragment) against the tournament's event list.
fn resolve_event<'a>(events: &'a [AdminEvent], needle: &str) -> Result<&'a AdminEvent> {
    if let Ok(id) = needle.parse::<u64>() {
        if let Some(event) = events.iter().find(|e| e.id == id) {
            return Ok(event);
        }
    }

    let lowered = needle.to_lowercase();
    let matches: Vec<&AdminEvent> = events
        .iter()
        .filter(|e| {
            event_short(&e.slug).to_lowercase().contains(&lowered)
                || e.name.as_deref().unwrap_or_default().to_lowercase().contains(&lowered)
        })
        .collect();

    let exact: Vec<&&AdminEvent> = matches
        .iter()
        .filter(|e| event_short(&e.slug).to_lowercase() == lowered || e.name.as_deref().unwrap_or_default().to_lowercase() == lowered)
        .collect();

    match (matches.as_slice(), exact.as_slice()) {
        ([one], _) => Ok(one),
        (_, [one]) => Ok(one),
        ([], _) => Err(anyhow!("no event matches `{needle}`; events are:\n{}", event_list(events))),
        (many, _) => Err(anyhow!(
            "`{needle}` is ambiguous; it matches:\n{}",
            event_list(&many.iter().map(|e| (*e).clone()).collect::<Vec<_>>())
        )),
    }
}

/// Resolves a fuzzy player query against the tournament's participants. The
/// match must be unique at its best tier; ambiguity is an error listing the
/// contenders (narrow the query or pass --user-id).
fn resolve_participant<'a>(participants: &'a [AdminParticipant], query: &str) -> Result<&'a AdminParticipant> {
    if let Ok(id) = query.parse::<u64>() {
        if let Some(p) = participants.iter().find(|p| p.user_id == Some(id) || p.id == Some(id)) {
            return Ok(p);
        }
    }

    let scored: Vec<(&AdminParticipant, MatchTier)> = participants
        .iter()
        .filter_map(|p| participant_tier(p, query).map(|tier| (p, tier)))
        .collect();
    let best = scored
        .iter()
        .map(|(_, tier)| *tier)
        .max()
        .ok_or_else(|| anyhow!("no participant matches `{query}`"))?;
    let top: Vec<&AdminParticipant> = scored.iter().filter(|(_, tier)| *tier == best).map(|(p, _)| *p).collect();

    match top.as_slice() {
        [one] => Ok(one),
        many => {
            let listing = many
                .iter()
                .map(|p| {
                    format!(
                        "  {}  (user {})",
                        display_tag(p),
                        p.user_id.map_or_else(|| "-".to_string(), |id| id.to_string())
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            Err(anyhow!(
                "`{query}` matches {} participants equally well:\n{listing}\nnarrow the query or pass --user-id",
                many.len()
            ))
        }
    }
}

fn participant_tier(p: &AdminParticipant, query: &str) -> Option<MatchTier> {
    let combined = display_tag(p);
    best_tier(
        query,
        [p.gamer_tag.as_str(), p.prefix.as_deref().unwrap_or_default(), combined.as_str()],
    )
}

fn display_tag(p: &AdminParticipant) -> String {
    match &p.prefix {
        Some(prefix) => format!("{prefix} | {}", p.gamer_tag),
        None => p.gamer_tag.clone(),
    }
}

/// `Prefix | Tag (start.gg/user/slug)` — the tag to search for in the admin
/// UI plus the profile link that confirms it is the right person.
fn profile_label(profile: &UserProfile) -> String {
    let tag = profile.gamer_tag.as_deref().unwrap_or("?");
    let tagged = match &profile.prefix {
        Some(prefix) => format!("{prefix} | {tag}"),
        None => tag.to_string(),
    };
    match &profile.slug {
        Some(slug) => format!("{tagged} (start.gg/{slug})"),
        None => tagged,
    }
}

fn event_label(event: &AdminEvent) -> String {
    match &event.name {
        Some(name) => format!("{name} [{}]", event_short(&event.slug)),
        None => event_short(&event.slug).to_string(),
    }
}

fn event_name_by_id(header: &AdminTournament, id: StartGgId) -> String {
    header
        .events
        .iter()
        .find(|e| e.id == id)
        .map_or_else(|| format!("event {id}"), |e| event_short(&e.slug).to_string())
}

fn event_list(events: &[AdminEvent]) -> String {
    events
        .iter()
        .map(|e| format!("  {:>10}  {}", e.id, event_label(e)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The last path segment of an event slug (`tournament/x/event/y` → `y`).
fn event_short(slug: &str) -> &str {
    slug.rsplit('/').next().unwrap_or(slug)
}

/// Accepts a bare slug, `tournament/foo`, or a full start.gg URL; returns the
/// pinned `tournament/foo` form.
fn normalize_tournament_slug(input: &str) -> String {
    let trimmed = input.trim().trim_end_matches('/');
    if let Some(ix) = trimmed.find("tournament/") {
        let rest = &trimmed[ix + "tournament/".len()..];
        let slug = rest.split('/').next().unwrap_or(rest);
        return format!("tournament/{slug}");
    }
    format!("tournament/{trimmed}")
}

/// The bare slug (`french-bread-rumble-100`) from any accepted tournament form.
fn bare_slug(input: &str) -> String {
    normalize_tournament_slug(input).trim_start_matches("tournament/").to_string()
}

/// The series stem of a bare slug: `french-bread-rumble-100` →
/// `french-bread-rumble`. A slug without a trailing number is its own stem.
fn series_stem(bare: &str) -> &str {
    match bare.rfind('-') {
        Some(ix) if !bare[ix + 1..].is_empty() && bare[ix + 1..].chars().all(|c| c.is_ascii_digit()) => &bare[..ix],
        _ => bare,
    }
}

fn format_date(unix_secs: Option<i64>) -> String {
    unix_secs
        .and_then(|secs| DateTime::from_timestamp(secs, 0))
        .map_or_else(|| "?".to_string(), |dt| dt.format("%Y-%m-%d").to_string())
}

fn confirm(prompt: &str) -> Result<bool> {
    print!("{prompt} [y/N] ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

fn resolve_token(flag: Option<&Path>) -> Result<GGRestToken> {
    if let Some(path) = flag {
        return token_from_file(path);
    }
    if let Ok(raw) = env::var("STARTGG_TOKEN") {
        return GGRestToken::from_str(raw.trim()).map_err(|e| anyhow!("invalid STARTGG_TOKEN: {e}"));
    }
    for candidate in TOKEN_FALLBACK_PATHS {
        let path = expand_home(candidate);
        if path.exists() {
            return token_from_file(&path);
        }
    }
    bail!(
        "no start.gg token: pass --token-file, set STARTGG_TOKEN, or place one at {}",
        TOKEN_FALLBACK_PATHS.join(" or ")
    );
}

/// The browser session for web registrations, when the operator names one:
/// `--web-session`, else the path in `$STARTGG_WEB_SESSION`. Never looked up
/// in a default location, so the web-app API is only used when asked for.
fn resolve_web_session(flag: Option<&Path>) -> Result<Option<WebSession>> {
    let path = flag
        .map(Path::to_path_buf)
        .or_else(|| env::var_os(WEB_SESSION_ENV).map(PathBuf::from));

    path.map(|path| WebSession::from_file(&path)).transpose()
}

fn token_from_file(path: &Path) -> Result<GGRestToken> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("reading token file {}", path.display()))?;
    GGRestToken::from_str(raw.trim()).map_err(|e| anyhow!("invalid token in {}: {e}", path.display()))
}

fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(path),
    }
}

#[cfg(test)]
mod tests {
    use bracket_tools_startgg::{AdminEvent, AdminParticipant, UserProfile};

    use super::{
        bare_slug, cache_usable, display_tag, event_short, normalize_tournament_slug, resolve_event, resolve_participant,
        route_registrations, series_stem, web_player, AddCandidate, Registration, ROSTER_FROZEN_AFTER_SECS,
    };
    use crate::web::WebPlayer;

    const TOKEN_OWNER: u64 = 1;
    const NEWCOMER: u64 = 2;
    const ATTENDEE: u64 = 3;

    fn registration(user_id: u64, attending: bool) -> Registration {
        let candidate = AddCandidate {
            user_id,
            label: format!("user {user_id}"),
            attending,
        };

        (candidate, vec![10])
    }

    fn routed_user_ids(registrations: &[Registration]) -> Vec<u64> {
        registrations.iter().map(|(candidate, _)| candidate.user_id).collect()
    }

    fn mixed_plan() -> Vec<Registration> {
        vec![
            registration(TOKEN_OWNER, false),
            registration(NEWCOMER, false),
            registration(ATTENDEE, true),
        ]
    }

    fn event(id: u64, short: &str, name: &str) -> AdminEvent {
        AdminEvent {
            id,
            slug: format!("tournament/t/event/{short}"),
            name: Some(name.to_string()),
        }
    }

    fn participant(tag: &str, prefix: Option<&str>, user_id: Option<u64>) -> AdminParticipant {
        AdminParticipant {
            id: Some(1),
            gamer_tag: tag.to_string(),
            prefix: prefix.map(str::to_string),
            checked_in: false,
            verified: true,
            user_id,
            user_slug: None,
            event_ids: vec![],
        }
    }

    #[test]
    fn a_web_session_takes_only_players_new_to_the_tournament() {
        let routed = route_registrations(mixed_plan(), Some(TOKEN_OWNER), true);

        assert_eq!(routed_user_ids(&routed.own), [TOKEN_OWNER]);
        assert_eq!(routed_user_ids(&routed.web), [NEWCOMER]);
        assert_eq!(routed_user_ids(&routed.admin_ui), [ATTENDEE]);
    }

    #[test]
    fn without_a_web_session_everyone_else_goes_to_the_admin_ui() {
        let routed = route_registrations(mixed_plan(), Some(TOKEN_OWNER), false);

        assert_eq!(routed_user_ids(&routed.own), [TOKEN_OWNER]);
        assert!(routed.web.is_empty());
        assert_eq!(routed_user_ids(&routed.admin_ui), [NEWCOMER, ATTENDEE]);
    }

    #[test]
    fn a_web_player_needs_a_player_record_and_a_tag() {
        let profile = UserProfile {
            id: NEWCOMER,
            slug: Some("user/abc123".to_string()),
            player_id: Some(77),
            gamer_tag: Some("Zelda".to_string()),
            prefix: None,
        };

        assert_eq!(
            web_player(profile.clone()),
            Some(WebPlayer {
                id: 77,
                gamer_tag: "Zelda".to_string(),
                prefix: None,
            })
        );
        assert_eq!(
            web_player(UserProfile {
                player_id: None,
                ..profile
            }),
            None
        );
    }

    #[test]
    fn tournament_slug_normalization() {
        for input in [
            "french-bread-rumble-100",
            "tournament/french-bread-rumble-100",
            "https://www.start.gg/tournament/french-bread-rumble-100/details",
            "https://www.start.gg/tournament/french-bread-rumble-100/",
        ] {
            assert_eq!(normalize_tournament_slug(input), "tournament/french-bread-rumble-100");
        }
    }

    #[test]
    fn event_resolution() {
        let events = vec![
            event(11, "ultimate-singles", "Ultimate Singles"),
            event(12, "ultimate-redemption", "Ultimate Redemption"),
            event(13, "melee-singles", "Melee Singles"),
        ];

        assert_eq!(resolve_event(&events, "redemption").unwrap().id, 12);
        assert_eq!(resolve_event(&events, "13").unwrap().id, 13);
        assert_eq!(resolve_event(&events, "Melee Singles").unwrap().id, 13);
        // `singles` hits all three event names ambiguously, exact match on none.
        assert!(resolve_event(&events, "singles").is_err());
        assert!(resolve_event(&events, "doubles").is_err());
    }

    #[test]
    fn participant_resolution() {
        let participants = vec![
            participant("Mango", Some("C9"), Some(501)),
            participant("Mangosteen", None, Some(502)),
            participant("Zelda", None, Some(503)),
        ];

        // Exact tag beats the prefix-tier match on Mangosteen.
        assert_eq!(resolve_participant(&participants, "mango").unwrap().user_id, Some(501));
        assert_eq!(resolve_participant(&participants, "502").unwrap().user_id, Some(502));
        assert_eq!(resolve_participant(&participants, "zel").unwrap().user_id, Some(503));
        assert!(resolve_participant(&participants, "nobody").is_err());

        let twins = vec![participant("Ken", None, Some(601)), participant("Kenny", Some("K"), Some(602))];
        // `ken` is exact on one, prefix on the other — unique at its best tier.
        assert_eq!(resolve_participant(&twins, "ken").unwrap().user_id, Some(601));
        // `ke` is a prefix of both — ambiguous.
        assert!(resolve_participant(&twins, "ke").is_err());
    }

    #[test]
    fn series_stems() {
        assert_eq!(series_stem("french-bread-rumble-100"), "french-bread-rumble");
        assert_eq!(series_stem("fbr-9"), "fbr");
        assert_eq!(series_stem("weekly"), "weekly");
        assert_eq!(series_stem("smash-64-arena"), "smash-64-arena");
        assert_eq!(series_stem("trailing-dash-"), "trailing-dash-");
    }

    #[test]
    fn bare_slugs() {
        assert_eq!(bare_slug("https://www.start.gg/tournament/fbr-100/details"), "fbr-100");
        assert_eq!(bare_slug("tournament/fbr-100"), "fbr-100");
        assert_eq!(bare_slug("fbr-100"), "fbr-100");
    }

    #[test]
    fn cache_freshness_policy() {
        let now = 1_000_000_000;
        // Comfortably past: cached roster is frozen.
        assert!(cache_usable(Some(now - ROSTER_FROZEN_AFTER_SECS - 1), now));
        // Recent, today, or upcoming: always refetch.
        assert!(!cache_usable(Some(now - 3600), now));
        assert!(!cache_usable(Some(now + 3600), now));
        assert!(!cache_usable(None, now));
    }

    #[test]
    fn display_helpers() {
        assert_eq!(display_tag(&participant("Mango", Some("C9"), None)), "C9 | Mango");
        assert_eq!(display_tag(&participant("Zelda", None, None)), "Zelda");
        assert_eq!(event_short("tournament/t/event/ultimate-singles"), "ultimate-singles");
    }
}
