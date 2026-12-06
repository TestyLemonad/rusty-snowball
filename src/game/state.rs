//! Parsing of the `arena_state` payload into typed structures.
//!
//! The shape of the payload is not pinned down by the specification, so every
//! field is looked up through a list of aliases (`x` / `pos_x` / `position.x`,
//! `hp` / `health` / `hp.current`, `enemies` / `bots`, …) and every list may be
//! encoded either as a JSON array or as an object map. Unknown fields degrade to
//! `None` instead of failing: the bot must keep playing even if the server adds
//! or renames something.
//!
//! When the payload cannot be understood the state is still returned, together
//! with [`ArenaState::diagnostics`], which the bot prints so the schema can be
//! adapted quickly.

use serde_json::Value;

use crate::game::geo::{Obstacle, Point, Segment};
use crate::mcp::payload::{self, Payload};

/// Candidate keys for the horizontal coordinate.
pub const X_KEYS: &[&str] = &[
    "x",
    "pos_x",
    "px",
    "x_pos",
    "x_coord",
    "coord_x",
    "position_x",
    "location_x",
    "col",
    "column",
];
/// Candidate keys for the vertical coordinate.
pub const Y_KEYS: &[&str] = &[
    "y",
    "pos_y",
    "py",
    "y_pos",
    "y_coord",
    "coord_y",
    "position_y",
    "location_y",
    "row",
];
/// Candidate keys for hit points.
const HP_KEYS: &[&str] = &[
    "hp",
    "hps",
    "health",
    "hit_points",
    "hitpoints",
    "hits",
    "current_hp",
    "hp_current",
    "health_points",
];
/// Candidate keys for maximum hit points.
const MAX_HP_KEYS: &[&str] = &[
    "max_hp",
    "max_health",
    "hp_max",
    "health_max",
    "max_hit_points",
    "total_hp",
    "hp_total",
];

const ENEMY_KEYS: &[&str] = &[
    "enemies",
    "bots",
    "opponents",
    "other_players",
    "other_bots",
    "players",
    "fighters",
    "rivals",
    "attackers",
    "hostiles",
    "hostile_units",
];
const SNOWMAN_KEYS: &[&str] = &[
    "snowmen",
    "snowman",
    "snowman_mobs",
    "mobs",
    "npcs",
    "monsters",
    "creatures",
    "neutrals",
];
const ENTITY_KEYS: &[&str] = &[
    "entities",
    "objects",
    "actors",
    "units",
    "targets",
    "characters",
];
const OBSTACLE_KEYS: &[&str] = &[
    "obstacles",
    "walls_barriers",
    "walls",
    "barriers",
    "blocks",
    "terrain",
    "rocks",
    "covers",
    "cover",
];
const ME_KEYS: &[&str] = &[
    "you",
    "me",
    "myself",
    "self",
    "my_player",
    "my_bot",
    "player",
    "character",
    "hero",
    "avatar",
    "player_state",
];
/// Keys of a flag that marks the bot itself inside a shared list.
const SELF_FLAG_KEYS: &[&str] = &[
    "is_you",
    "is_me",
    "is_self",
    "is_main",
    "is_current",
    "you",
    "me",
    "self",
    "mine",
    "controlled_by_you",
];
/// Keys that reference the bot id at the top level.
const MY_ID_KEYS: &[&str] = &[
    "you",
    "me",
    "self",
    "your_player",
    "your_bot",
    "your_id",
    "you_id",
    "my_id",
    "self_id",
    "player_id",
    "my_player_id",
    "current_player_id",
];
/// Flat layout: `{"my_x": 1, "my_y": 2, "my_hp": 100}`.
const MY_X_KEYS: &[&str] = &["my_x", "your_x", "you_x", "self_x", "player_x", "hero_x"];
const MY_Y_KEYS: &[&str] = &["my_y", "your_y", "you_y", "self_y", "player_y", "hero_y"];
const MY_HP_KEYS: &[&str] = &[
    "my_hp",
    "your_hp",
    "you_hp",
    "self_hp",
    "player_hp",
    "hero_hp",
];
const DEAD_KEYS: &[&str] = &[
    "dead",
    "is_dead",
    "eliminated",
    "destroyed",
    "killed",
    "removed",
    "out",
];
const ALIVE_KEYS: &[&str] = &["alive", "is_alive", "active", "in_game", "in_play"];

/// What kind of actor an entity is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityKind {
    /// The bot itself.
    Player,
    /// Another bot (the usual opponent).
    EnemyBot,
    /// Boss with a lot of health.
    Boss,
    /// Snowman mob — usually the easiest target.
    Snowman,
    /// Any other neutral creature.
    Mob,
    /// Kind could not be determined.
    Unknown,
}

impl EntityKind {
    /// Base priority used by the target picker (higher is more attractive).
    pub fn priority(self) -> f64 {
        match self {
            EntityKind::EnemyBot => 100.0,
            EntityKind::Boss => 90.0,
            EntityKind::Snowman => 60.0,
            EntityKind::Mob => 45.0,
            EntityKind::Player => 0.0,
            EntityKind::Unknown => 25.0,
        }
    }

    /// Short label for logs.
    pub fn as_str(self) -> &'static str {
        match self {
            EntityKind::Player => "player",
            EntityKind::EnemyBot => "bot",
            EntityKind::Boss => "boss",
            EntityKind::Snowman => "snowman",
            EntityKind::Mob => "mob",
            EntityKind::Unknown => "entity",
        }
    }
}

/// A single actor on the arena.
#[derive(Debug, Clone, PartialEq)]
pub struct Entity {
    /// Server-side identifier, when published.
    pub id: Option<String>,
    /// Nickname or type name, when published.
    pub name: Option<String>,
    /// Kind of actor.
    pub kind: EntityKind,
    /// Current position.
    pub position: Point,
    /// Current hit points.
    pub hp: Option<f64>,
    /// Maximum hit points.
    pub max_hp: Option<f64>,
    /// Whether the actor is still in the game.
    pub alive: bool,
}

impl Entity {
    /// Remaining health in `0.0..=1.0`, when both values are known.
    pub fn hp_ratio(&self) -> Option<f64> {
        match (self.hp, self.max_hp) {
            (Some(hp), Some(max)) if max > 0.0 => Some((hp / max).clamp(0.0, 1.0)),
            (Some(hp), _) => Some((hp / 100.0).clamp(0.0, 1.0)),
            _ => None,
        }
    }

    /// Short human readable label used in logs.
    pub fn label(&self) -> String {
        let name = self
            .name
            .clone()
            .or_else(|| self.id.clone())
            .unwrap_or_else(|| self.kind.as_str().to_string());
        match self.hp {
            Some(hp) => format!("{name}[{hp:.0}hp]"),
            None => name,
        }
    }
}

/// Everything the bot knows about the current turn.
#[derive(Debug, Clone)]
pub struct ArenaState {
    /// Turn counter, when published.
    pub turn: Option<u64>,
    /// Turn phase (`aim`, `move`, `waiting`, …).
    pub phase: Option<String>,
    /// Seconds left in the current turn.
    pub timer: Option<f64>,
    /// The bot itself.
    pub me: Option<Entity>,
    /// Enemy bots.
    pub enemies: Vec<Entity>,
    /// Snowmen / mobs.
    pub snowmen: Vec<Entity>,
    /// Obstacles (walls and other cover).
    pub obstacles: Vec<Obstacle>,
    /// Arena size `(width, height)` when published.
    pub map_size: Option<Point>,
    /// Untouched payload, kept for debug logging.
    pub raw: Value,
}

impl ArenaState {
    /// Parses a `tools/call` result of `arena_state`.
    pub fn from_tool_result(raw: &Value) -> Self {
        let payload = Payload::from_tool_result(raw);
        Self::parse(payload.value())
    }

    /// Parses an already unwrapped state object.
    pub fn parse(root: &Value) -> Self {
        let obstacles = payload::list_in(root, OBSTACLE_KEYS)
            .iter()
            .filter_map(|item| parse_obstacle(item))
            .collect();

        let mut enemies: Vec<Entity> = Vec::new();
        let mut snowmen: Vec<Entity> = Vec::new();
        let mut me = parse_me_explicit(root);

        // Explicit lists first, remembering the "this is me" markers some
        // servers put on the entry inside a shared `players` array.
        for item in payload::list_in(root, ENEMY_KEYS) {
            if let Some(entity) = parse_entity(item, EntityKind::EnemyBot) {
                if self_marked(item) {
                    me.get_or_insert_with(|| into_player(entity.clone()));
                    continue;
                }
                if !entity.alive {
                    continue;
                }
                // a shared `players` array may still tag mobs by type
                if matches!(entity.kind, EntityKind::Snowman | EntityKind::Mob) {
                    snowmen.push(entity);
                } else {
                    enemies.push(entity);
                }
            }
        }
        for item in payload::list_in(root, SNOWMAN_KEYS) {
            if let Some(entity) = parse_entity(item, EntityKind::Snowman) {
                if self_marked(item) {
                    me.get_or_insert_with(|| into_player(entity.clone()));
                    continue;
                }
                if entity.alive {
                    snowmen.push(entity);
                }
            }
        }

        // A single `entities` array may hold everything, tagged by type.
        if enemies.is_empty() && snowmen.is_empty() {
            for item in payload::list_in(root, ENTITY_KEYS) {
                let Some(entity) = parse_entity(item, EntityKind::Unknown) else {
                    continue;
                };
                if self_marked(item) || entity.kind == EntityKind::Player {
                    me.get_or_insert_with(|| into_player(entity.clone()));
                    continue;
                }
                if !entity.alive {
                    continue;
                }
                match entity.kind {
                    EntityKind::Snowman | EntityKind::Mob => snowmen.push(entity),
                    _ => enemies.push(entity),
                }
            }
        }

        // Fallbacks for the bot itself: by id reference, then flat keys.
        if me.is_none() {
            me = parse_me_by_reference(root, &enemies, &snowmen).or_else(|| parse_me_flat(root));
        }
        if let Some(me) = &me {
            enemies.retain(|entity| !same_actor(entity, me));
            snowmen.retain(|entity| !same_actor(entity, me));
        }

        Self {
            turn: payload::number_in(
                root,
                &[
                    "turn",
                    "turn_number",
                    "round",
                    "round_number",
                    "tick",
                    "step",
                    "move_number",
                    "turn_index",
                ],
            )
            .map(|value| value.max(0.0) as u64),
            phase: payload::string_in(
                root,
                &[
                    "phase",
                    "turn_phase",
                    "stage",
                    "mode",
                    "turn_state",
                    "state",
                    "status",
                ],
            ),
            timer: payload::number_in(
                root,
                &[
                    "timer",
                    "time_left",
                    "time_remaining",
                    "remaining",
                    "seconds_left",
                    "timeout",
                    "deadline",
                    "time_to_act",
                    "turn_time_left",
                    "time_limit",
                ],
            ),
            me,
            enemies,
            snowmen,
            obstacles,
            map_size: parse_map_size(root),
            raw: root.clone(),
        }
    }

    /// `true` when the bot is still able to act.
    pub fn is_alive(&self) -> bool {
        self.me.as_ref().map(|me| me.alive).unwrap_or(true)
    }

    /// `true` when the arena is between turns (lobby, waiting for opponents).
    ///
    /// Only explicit "we are not playing yet" phases count: being too eager
    /// here is what makes a bot stand still while it is being shot at.
    pub fn is_waiting(&self) -> bool {
        let phase = self.phase.as_deref().unwrap_or("").to_ascii_lowercase();
        if phase.is_empty() {
            return false;
        }
        [
            "waiting",
            "lobby",
            "queue",
            "matchmaking",
            "awaiting",
            "idle",
            "joining",
        ]
        .iter()
        .any(|needle| phase.contains(needle))
    }

    /// `true` when the match is over and a new `arena_join` is required.
    pub fn is_finished(&self) -> bool {
        let phase = self.phase.as_deref().unwrap_or("").to_ascii_lowercase();
        if phase.is_empty() {
            return false;
        }
        phase == "over"
            || [
                "finished",
                "ended",
                "game_over",
                "gameover",
                "match_end",
                "results",
                "closed",
            ]
            .iter()
            .any(|needle| phase.contains(needle))
    }

    /// All hostile or neutral targets the bot may shoot at.
    pub fn targets(&self) -> impl Iterator<Item = &Entity> {
        self.enemies
            .iter()
            .chain(self.snowmen.iter())
            .filter(|entity| entity.alive)
    }

    /// Distance from `point` to the closest known obstacle (infinite if none).
    pub fn obstacle_clearance(&self, point: Point) -> f64 {
        self.obstacles
            .iter()
            .map(|obstacle| obstacle.clearance(point))
            .fold(f64::INFINITY, f64::min)
    }

    /// `true` when `point` lies inside the arena bounds (when they are known).
    pub fn contains(&self, point: Point) -> bool {
        match self.map_size {
            Some(size) => {
                point.x >= 0.0 && point.y >= 0.0 && point.x <= size.x && point.y <= size.y
            }
            None => true,
        }
    }

    /// Diagonal of the arena, used to normalise distances.
    pub fn diagonal(&self) -> f64 {
        self.map_size
            .map(|size| size.x.hypot(size.y))
            .filter(|diagonal| *diagonal > 0.0)
            .unwrap_or(100.0)
    }

    /// `true` when the payload is a lobby snapshot without our own player.
    pub fn is_spectator(&self) -> bool {
        self.me.is_none()
    }

    /// Short human readable summary of what was parsed — printed when the bot
    /// cannot act, so the schema can be adapted in minutes instead of hours.
    pub fn diagnostics(&self) -> String {
        let keys = match self.raw.as_object() {
            Some(map) => map.keys().take(24).cloned().collect::<Vec<_>>().join(","),
            None => format!("<{}>", json_kind(&self.raw)),
        };
        format!(
            "me={} enemies={} snowmen={} obstacles={} phase={} turn={} top_keys=[{keys}]",
            if self.me.is_some() {
                "есть"
            } else {
                "НЕТ"
            },
            self.enemies.len(),
            self.snowmen.len(),
            self.obstacles.len(),
            self.phase.as_deref().unwrap_or("-"),
            self.turn
                .map(|turn| turn.to_string())
                .unwrap_or_else(|| "-".to_string()),
        )
    }
}

fn json_kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn into_player(mut entity: Entity) -> Entity {
    entity.kind = EntityKind::Player;
    entity
}

fn same_actor(a: &Entity, b: &Entity) -> bool {
    match (&a.id, &b.id) {
        (Some(left), Some(right)) => left == right,
        _ => match (&a.name, &b.name) {
            (Some(left), Some(right)) => left == right,
            _ => false,
        },
    }
}

/// `true` when the server flagged this entry as "the bot itself".
fn self_marked(value: &Value) -> bool {
    if payload::bool_in(value, SELF_FLAG_KEYS).unwrap_or(false) {
        return true;
    }
    payload::string_in(value, &["owner", "controller", "controlled_by"])
        .map(|owner| {
            let owner = owner.to_ascii_lowercase();
            owner == "you" || owner == "me" || owner == "self"
        })
        .unwrap_or(false)
}

/// Entities explicitly published as the bot (`player`, `me`, `you`, …).
fn parse_me_explicit(root: &Value) -> Option<Entity> {
    for key in ME_KEYS {
        for item in payload::list_in(root, &[key]) {
            if let Some(entity) = parse_entity(item, EntityKind::Player) {
                return Some(into_player(entity));
            }
        }
    }
    None
}

/// Resolves `{"your_id": 42}` against the entity lists.
fn parse_me_by_reference(root: &Value, enemies: &[Entity], snowmen: &[Entity]) -> Option<Entity> {
    for key in MY_ID_KEYS {
        let Some(reference) = payload::lookup(root, &[key]).and_then(payload::as_string) else {
            continue;
        };
        let matches = |entity: &Entity| {
            entity.id.as_deref() == Some(reference.as_str())
                || entity.name.as_deref() == Some(reference.as_str())
        };
        if let Some(found) = enemies.iter().chain(snowmen.iter()).find(|e| matches(e)) {
            return Some(into_player(found.clone()));
        }
        for keys in [ENEMY_KEYS, SNOWMAN_KEYS, ENTITY_KEYS] {
            for item in payload::list_in(root, keys) {
                if let Some(entity) = parse_entity(item, EntityKind::Unknown) {
                    if matches(&entity) {
                        return Some(into_player(entity));
                    }
                }
            }
        }
    }
    None
}

/// Flat layout, e.g. `{"my_x": 1, "my_y": 2, "my_hp": 100}`.
fn parse_me_flat(root: &Value) -> Option<Entity> {
    let x = payload::number_in(root, MY_X_KEYS)?;
    let y = payload::number_in(root, MY_Y_KEYS)?;
    let (hp, max_hp) = hit_points(root, MY_HP_KEYS);
    Some(Entity {
        id: payload::string_in(root, &["your_id", "my_id", "player_id", "self_id"]),
        name: payload::string_in(root, &["your_name", "my_name", "bot_name", "nickname"]),
        kind: EntityKind::Player,
        position: Point::new(x, y),
        hp,
        max_hp,
        alive: alive_flag(root, hp),
    })
}

fn parse_entity(value: &Value, default_kind: EntityKind) -> Option<Entity> {
    if value.is_null() || (value.is_array() && value.as_array().map(Vec::is_empty).unwrap_or(true))
    {
        return None;
    }
    let position = payload::point_in(value, X_KEYS, Y_KEYS)?;
    let kind = entity_kind(value).unwrap_or(default_kind);
    let (hp, max_hp) = hit_points(value, HP_KEYS);
    let max_hp = max_hp.or_else(|| payload::number_in(value, MAX_HP_KEYS));

    Some(Entity {
        id: payload::string_in(
            value,
            &["id", "player_id", "bot_id", "entity_id", "uid", "key"],
        ),
        name: payload::string_in(value, &["name", "nick", "nickname", "title", "login"]),
        kind,
        position,
        hp,
        max_hp,
        alive: alive_flag(value, hp),
    })
}

/// Hit points may be a number (`"hp": 80`) or an object (`"hp": {"current": 80,
/// "max": 100}`); both spellings (and numeric strings) are accepted.
fn hit_points(value: &Value, keys: &[&str]) -> (Option<f64>, Option<f64>) {
    let Some(node) = payload::lookup(value, keys) else {
        return (None, None);
    };
    match node {
        Value::Object(_) => {
            let current = payload::number_in(
                node,
                &[
                    "current",
                    "value",
                    "now",
                    "amount",
                    "hp",
                    "points",
                    "remaining",
                ],
            );
            let max =
                payload::number_in(node, &["max", "maximum", "total", "max_hp", "cap", "limit"]);
            (current, max)
        }
        _ => (payload::number(node), None),
    }
}

fn alive_flag(value: &Value, hp: Option<f64>) -> bool {
    if payload::bool_in(value, DEAD_KEYS).unwrap_or(false) {
        return false;
    }
    if payload::bool_in(value, ALIVE_KEYS)
        .map(|alive| !alive)
        .unwrap_or(false)
    {
        return false;
    }
    if let Some(status) = payload::string_in(value, &["status", "condition", "life_state"]) {
        let status = status.to_ascii_lowercase();
        if ["dead", "eliminat", "destroy", "killed", "defeated"]
            .iter()
            .any(|needle| status.contains(needle))
        {
            return false;
        }
    }
    hp.map(|hp| hp > 0.0).unwrap_or(true)
}

fn entity_kind(value: &Value) -> Option<EntityKind> {
    let raw = payload::string_in(
        value,
        &["type", "kind", "role", "category", "class", "entity_type"],
    )?;
    let raw = raw.to_ascii_lowercase();
    if raw.contains("boss") {
        Some(EntityKind::Boss)
    } else if raw.contains("snow") {
        Some(EntityKind::Snowman)
    } else if raw.contains("bot") || raw.contains("enemy") || raw.contains("opponent") {
        Some(EntityKind::EnemyBot)
    } else if raw.contains("mob") || raw.contains("monster") || raw.contains("npc") {
        Some(EntityKind::Mob)
    } else if raw.contains("player")
        || raw.contains("human")
        || raw.contains("self")
        || raw.contains("hero")
    {
        Some(EntityKind::Player)
    } else {
        Some(EntityKind::Unknown)
    }
}

fn parse_map_size(root: &Value) -> Option<Point> {
    let node = payload::lookup(
        root,
        &[
            "map_size",
            "size",
            "bounds",
            "dimensions",
            "map",
            "arena_size",
            "field",
            "grid",
        ],
    )?;
    payload::point_in(
        node,
        &["width", "w", "x", "max_x", "size_x", "cols"],
        &["height", "h", "y", "max_y", "size_y", "rows"],
    )
}

fn parse_obstacle(value: &Value) -> Option<Obstacle> {
    let label = payload::string_in(value, &["type", "kind", "name", "label"]);
    let mut segments = Vec::new();

    // Line: {"x1":…, "y1":…, "x2":…, "y2":…}
    let x1 = payload::number_in(value, &["x1", "ax", "start_x", "from_x"]);
    let y1 = payload::number_in(value, &["y1", "ay", "start_y", "from_y"]);
    let x2 = payload::number_in(value, &["x2", "bx", "end_x", "to_x"]);
    let y2 = payload::number_in(value, &["y2", "by", "end_y", "to_y"]);
    if let (Some(x1), Some(y1), Some(x2), Some(y2)) = (x1, y1, x2, y2) {
        segments.push(Segment::new(Point::new(x1, y1), Point::new(x2, y2)));
        return Some(Obstacle { segments, label });
    }

    // Rectangle: {"x":…, "y":…, "w":…, "h":…}
    if let (Some(x), Some(y)) = (
        payload::number_in(value, X_KEYS),
        payload::number_in(value, Y_KEYS),
    ) {
        let width = payload::number_in(value, &["w", "width", "size_x"]);
        let height = payload::number_in(value, &["h", "height", "size_y"]);
        if let (Some(width), Some(height)) = (width, height) {
            let top_left = Point::new(x, y);
            let top_right = Point::new(x + width, y);
            let bottom_right = Point::new(x + width, y + height);
            let bottom_left = Point::new(x, y + height);
            segments.extend([
                Segment::new(top_left, top_right),
                Segment::new(top_right, bottom_right),
                Segment::new(bottom_right, bottom_left),
                Segment::new(bottom_left, top_left),
            ]);
            return Some(Obstacle { segments, label });
        }
        segments.push(Segment::point(Point::new(x, y)));
    }

    // Polyline: {"points": [[x, y], …]}
    if let Some(points) = payload::lookup(value, &["points", "vertices", "path", "coords"]) {
        if let Some(points) = points.as_array() {
            let parsed: Vec<Point> = points
                .iter()
                .filter_map(|point| payload::point_in(point, X_KEYS, Y_KEYS))
                .collect();
            match parsed.len() {
                0 => {}
                1 => segments.push(Segment::point(parsed[0])),
                _ => segments.extend(parsed.windows(2).map(|pair| Segment::new(pair[0], pair[1]))),
            }
        }
    }

    if segments.is_empty() {
        None
    } else {
        Some(Obstacle { segments, label })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_a_canonical_payload() {
        let raw = json!({
            "turn": 4,
            "phase": "aim",
            "timer": 12.5,
            "player": {"id": "p1", "x": 1.0, "y": 2.0, "hp": 80, "max_hp": 100},
            "enemies": [
                {"id": "e1", "name": "Frost", "x": 10.0, "y": 2.0, "hp": 30, "max_hp": 100},
                {"id": "e2", "name": "Glacier", "x": -5.0, "y": 7.0, "hp": 100, "max_hp": 100}
            ],
            "snowmen": [{"id": "s1", "x": 3.0, "y": 3.0, "hp": 10}],
            "obstacles": [{"x1": 5.0, "y1": 0.0, "x2": 5.0, "y2": 20.0}],
            "map": {"width": 40.0, "height": 30.0}
        });
        let state = ArenaState::parse(&raw);

        assert_eq!(state.turn, Some(4));
        assert_eq!(state.phase.as_deref(), Some("aim"));
        assert_eq!(state.timer, Some(12.5));
        let me = state.me.as_ref().expect("player");
        assert_eq!(me.position, Point::new(1.0, 2.0));
        assert_eq!(me.hp, Some(80.0));
        assert!(state.is_alive());
        assert_eq!(state.enemies.len(), 2);
        assert_eq!(state.snowmen.len(), 1);
        assert_eq!(state.obstacles.len(), 1);
        assert_eq!(state.map_size, Some(Point::new(40.0, 30.0)));
        assert!(state.contains(Point::new(39.0, 29.0)));
        assert!(!state.contains(Point::new(-1.0, 0.0)));
        assert!((state.diagonal() - 50.0).abs() < 1e-9);
    }

    #[test]
    fn adapts_to_alternative_field_names() {
        let raw = json!({
            "data": {
                "state": {
                    "turn_number": "7",
                    "turn_phase": "waiting",
                    "time_left": 3,
                    "me": {"position": {"pos_x": 0, "pos_y": 0}, "health": 40},
                    "bots": [{"pos_x": 4, "pos_y": 4, "health": 5, "is_dead": false}],
                    "snowman": [{"x": 1, "y": 1, "health": 0}],
                    "walls": [{"x": 2, "y": 2, "w": 2, "h": 2}]
                }
            }
        });
        let inner = raw["data"]["state"].clone();
        let state = ArenaState::parse(&inner);
        assert_eq!(state.turn, Some(7));
        assert!(state.is_waiting());
        assert_eq!(state.timer, Some(3.0));
        assert_eq!(state.me.as_ref().map(|me| me.hp), Some(Some(40.0)));
        assert_eq!(state.enemies.len(), 1);
        assert!(state.snowmen.is_empty());
        assert_eq!(state.obstacles.len(), 1);
        assert_eq!(state.obstacles[0].segments.len(), 4);
    }

    #[test]
    fn parses_mcp_wrapped_results() {
        let raw = json!({
            "content": [{"type": "text", "text": "{\"turn\": 1, \"player\": {\"x\": 0, \"y\": 0}}"}]
        });
        let state = ArenaState::from_tool_result(&raw);
        assert_eq!(state.turn, Some(1));
        assert!(state.me.is_some());
    }

    #[test]
    fn classifies_entity_kinds() {
        let entity = |json: Value| parse_entity(&json, EntityKind::Unknown).expect("entity");
        assert_eq!(
            entity(json!({"x": 0, "y": 0, "type": "IceBoss"})).kind,
            EntityKind::Boss
        );
        assert_eq!(
            entity(json!({"x": 0, "y": 0, "kind": "snowman"})).kind,
            EntityKind::Snowman
        );
        assert_eq!(
            entity(json!({"x": 0, "y": 0, "role": "enemy_bot"})).kind,
            EntityKind::EnemyBot
        );
        assert_eq!(
            entity(json!({"x": 0, "y": 0, "class": "mob"})).kind,
            EntityKind::Mob
        );
        assert_eq!(entity(json!({"x": 0, "y": 0})).kind, EntityKind::Unknown);
    }

    #[test]
    fn detects_dead_actors() {
        let raw = json!({
            "player": {"x": 0, "y": 0, "hp": 0},
            "enemies": [{"x": 1, "y": 1, "hp": 50, "eliminated": true}]
        });
        let state = ArenaState::parse(&raw);
        assert!(!state.is_alive());
        assert!(state.enemies.is_empty());
        assert_eq!(state.targets().count(), 0);
    }

    #[test]
    fn resolves_self_reference_by_id() {
        let raw = json!({
            "you": "p9",
            "players": [
                {"id": "p9", "x": 5, "y": 5, "hp": 100},
                {"id": "e1", "x": 9, "y": 9, "hp": 100}
            ]
        });
        let state = ArenaState::parse(&raw);
        let me = state.me.as_ref().expect("self");
        assert_eq!(me.position, Point::new(5.0, 5.0));
        assert_eq!(state.enemies.len(), 1);
        assert_eq!(state.enemies[0].id.as_deref(), Some("e1"));
    }

    #[test]
    fn resolves_the_bot_by_an_id_key() {
        let raw = json!({
            "your_id": 42,
            "players": [
                {"id": 42, "x": 5, "y": 5, "hp": 100},
                {"id": 7, "x": 9, "y": 9, "hp": 100}
            ]
        });
        let state = ArenaState::parse(&raw);
        assert_eq!(
            state.me.as_ref().map(|me| me.position),
            Some(Point::new(5.0, 5.0))
        );
        assert_eq!(state.enemies.len(), 1);
    }

    #[test]
    fn finds_the_bot_inside_a_shared_list_by_flag() {
        let raw = json!({
            "turn": 2,
            "players": {
                "a": {"id": "a", "x": 1, "y": 1, "hp": 100, "is_you": true},
                "b": {"id": "b", "x": 4, "y": 1, "hp": 80}
            }
        });
        let state = ArenaState::parse(&raw);
        assert_eq!(
            state.me.as_ref().map(|me| me.position),
            Some(Point::new(1.0, 1.0))
        );
        assert_eq!(state.enemies.len(), 1);
        assert_eq!(state.targets().count(), 1);
    }

    #[test]
    fn reads_flat_my_coordinates() {
        let raw = json!({
            "turn": 5,
            "phase": "battle",
            "my_x": 3,
            "my_y": 4,
            "my_hp": "70",
            "enemies": {"bot-1": {"x": 10, "y": 4, "hp": 100}}
        });
        let state = ArenaState::parse(&raw);
        let me = state.me.as_ref().expect("flat player");
        assert_eq!(me.position, Point::new(3.0, 4.0));
        assert_eq!(me.hp, Some(70.0));
        assert_eq!(state.enemies.len(), 1, "{:?}", state);
        assert!(!state.is_waiting());
        assert!(!state.is_finished());
    }

    #[test]
    fn reads_object_entity_maps_and_nested_hp() {
        let raw = json!({
            "player": {"x": 0, "y": 0, "hp": {"current": 80, "max": 120}},
            "enemies": {
                "first": {"id": "first", "x": 4, "y": 0, "hp": {"current": 20, "max": 100}},
                "second": {"id": "second", "x": 8, "y": 0, "hp": 100}
            }
        });
        let state = ArenaState::parse(&raw);
        let me = state.me.as_ref().expect("player");
        assert_eq!(me.hp, Some(80.0));
        assert_eq!(me.max_hp, Some(120.0));
        assert_eq!(state.enemies.len(), 2);
        assert_eq!(state.enemies[0].hp, Some(20.0));
        assert_eq!(state.enemies[0].max_hp, Some(100.0));
    }

    #[test]
    fn status_strings_mark_dead_entities() {
        let raw = json!({
            "player": {"x": 0, "y": 0, "status": "eliminated"},
            "enemies": [{"x": 1, "y": 1, "status": "defeated"}]
        });
        let state = ArenaState::parse(&raw);
        assert!(!state.is_alive());
        assert!(state.enemies.is_empty());
    }

    #[test]
    fn parses_obstacle_shapes() {
        let line = parse_obstacle(&json!({"type": "wall", "x1": 0, "y1": 0, "x2": 0, "y2": 5}))
            .expect("line");
        assert_eq!(line.label.as_deref(), Some("wall"));
        assert_eq!(line.segments.len(), 1);

        let point = parse_obstacle(&json!({"x": 3, "y": 4})).expect("point");
        assert!((point.clearance(Point::new(0.0, 0.0)) - 5.0).abs() < 1e-9);

        let polyline = parse_obstacle(&json!({"points": [[0, 0], [1, 1], [2, 0]]})).expect("poly");
        assert_eq!(polyline.segments.len(), 2);

        assert!(parse_obstacle(&json!({"nothing": true})).is_none());
    }

    #[test]
    fn hp_ratio_handles_missing_max_hp() {
        let entity = Entity {
            id: None,
            name: None,
            kind: EntityKind::EnemyBot,
            position: Point::ORIGIN,
            hp: Some(25.0),
            max_hp: None,
            alive: true,
        };
        assert_eq!(entity.hp_ratio(), Some(0.25));
        assert_eq!(entity.label(), "bot[25hp]");
    }

    #[test]
    fn detects_finished_matches_only_for_explicit_phases() {
        assert!(ArenaState::parse(&json!({"phase": "match_finished"})).is_finished());
        assert!(ArenaState::parse(&json!({"phase": "over"})).is_finished());
        // "completed the turn" is not the end of the match
        assert!(!ArenaState::parse(&json!({"phase": "turn_completed"})).is_finished());
        // and preparing is not waiting: the bot should still act
        assert!(!ArenaState::parse(&json!({"phase": "preparation"})).is_waiting());
        assert!(ArenaState::parse(&json!({"phase": "waiting_for_opponent"})).is_waiting());
        assert!(!ArenaState::parse(&json!({"phase": "aim"})).is_waiting());
    }

    #[test]
    fn diagnostics_are_informative() {
        let empty = ArenaState::parse(&json!({"foo": 1, "bar": []}));
        assert!(empty.is_spectator());
        let text = empty.diagnostics();
        assert!(text.contains("me=НЕТ"), "{text}");
        assert!(text.contains("top_keys=["), "{text}");
        assert!(text.contains("foo") && text.contains("bar"), "{text}");

        let full =
            ArenaState::parse(&json!({"player": {"x": 0, "y": 0}, "enemies": [{"x": 1, "y": 1}]}));
        assert!(full.diagnostics().contains("me=есть"));
    }
}
