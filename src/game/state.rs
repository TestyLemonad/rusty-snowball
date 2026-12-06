//! Parsing of the `arena_state` payload into typed structures.
//!
//! The shape of the payload is not fully specified by the server, so every
//! field is looked up through a list of aliases (`x` / `pos_x` / `position.x`,
//! `hp` / `health`, `enemies` / `bots`, …). Unknown fields degrade to `None`
//! instead of failing: the bot must keep playing even if the server adds or
//! renames something.

use serde_json::Value;

use crate::game::geo::{Obstacle, Point, Segment};
use crate::mcp::payload::{self, Payload};

/// Candidate keys for the horizontal coordinate.
pub const X_KEYS: &[&str] = &[
    "x",
    "pos_x",
    "px",
    "x_coord",
    "coord_x",
    "position_x",
    "col",
];
/// Candidate keys for the vertical coordinate.
pub const Y_KEYS: &[&str] = &[
    "y",
    "pos_y",
    "py",
    "y_coord",
    "coord_y",
    "position_y",
    "row",
];
/// Candidate keys for hit points.
const HP_KEYS: &[&str] = &["hp", "health", "hit_points", "hitpoints", "hits"];
/// Candidate keys for maximum hit points.
const MAX_HP_KEYS: &[&str] = &[
    "max_hp",
    "max_health",
    "hp_max",
    "health_max",
    "max_hit_points",
];

const ENEMY_KEYS: &[&str] = &[
    "enemies",
    "bots",
    "opponents",
    "other_players",
    "other_bots",
    "players",
    "fighters",
];
const SNOWMAN_KEYS: &[&str] = &[
    "snowmen",
    "snowman",
    "mobs",
    "npcs",
    "monsters",
    "creatures",
    "neutrals",
];
const ENTITY_KEYS: &[&str] = &["entities", "objects", "actors", "units"];
const OBSTACLE_KEYS: &[&str] = &[
    "obstacles",
    "walls",
    "barriers",
    "blocks",
    "terrain",
    "rocks",
    "covers",
];
const ME_KEYS: &[&str] = &[
    "you",
    "me",
    "self",
    "my_player",
    "player",
    "character",
    "hero",
    "avatar",
];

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
            .unwrap_or_else(|| match self.kind {
                EntityKind::EnemyBot => "bot".to_string(),
                EntityKind::Snowman => "snowman".to_string(),
                EntityKind::Boss => "boss".to_string(),
                EntityKind::Mob => "mob".to_string(),
                EntityKind::Player => "player".to_string(),
                EntityKind::Unknown => "entity".to_string(),
            });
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
        let obstacles = payload::array_in(root, OBSTACLE_KEYS)
            .map(|items| items.iter().filter_map(parse_obstacle).collect())
            .unwrap_or_default();

        let mut enemies = collect_entities(root, ENEMY_KEYS, EntityKind::EnemyBot);
        let mut snowmen = collect_entities(root, SNOWMAN_KEYS, EntityKind::Snowman);

        // A single `entities` array may hold everything, tagged by type.
        if enemies.is_empty() && snowmen.is_empty() {
            for entity in collect_entities(root, ENTITY_KEYS, EntityKind::Unknown) {
                match entity.kind {
                    EntityKind::Snowman | EntityKind::Mob => snowmen.push(entity),
                    EntityKind::Player => {}
                    _ => enemies.push(entity),
                }
            }
        }

        let me = parse_me(root);
        if let Some(me) = &me {
            enemies.retain(|entity| !same_actor(entity, me));
            snowmen.retain(|entity| !same_actor(entity, me));
        }

        Self {
            turn: payload::number_in(
                root,
                &["turn", "turn_number", "round", "tick", "move_number"],
            )
            .map(|value| value.max(0.0) as u64),
            phase: payload::string_in(root, &["phase", "turn_phase", "stage", "state", "status"]),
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
                ],
            ),
            me,
            enemies,
            snowmen,
            obstacles,
            map_size: payload::lookup(root, &["map_size", "size", "bounds", "dimensions", "map"])
                .and_then(|value| {
                    payload::point_in(value, &["width", "w", "x"], &["height", "h", "y"])
                }),
            raw: root.clone(),
        }
    }

    /// `true` when the bot is still able to act.
    pub fn is_alive(&self) -> bool {
        self.me.as_ref().map(|me| me.alive).unwrap_or(true)
    }

    /// `true` when the arena is between turns (lobby, waiting for opponents).
    pub fn is_waiting(&self) -> bool {
        let phase = self.phase.as_deref().unwrap_or("").to_ascii_lowercase();
        ["wait", "lobby", "queue", "matchmaking", "prep"]
            .iter()
            .any(|needle| phase.contains(needle))
    }

    /// `true` when the match is over and a new `arena_join` is required.
    pub fn is_finished(&self) -> bool {
        let phase = self.phase.as_deref().unwrap_or("").to_ascii_lowercase();
        ["finish", "ended", "over", "closed", "result", "complete"]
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

fn collect_entities(root: &Value, keys: &[&str], default_kind: EntityKind) -> Vec<Entity> {
    let Some(items) = payload::array_in(root, keys) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| parse_entity(item, default_kind))
        .filter(|entity| entity.alive)
        .collect()
}

fn parse_me(root: &Value) -> Option<Entity> {
    for key in ME_KEYS {
        let Some(value) = payload::lookup(root, &[key]) else {
            continue;
        };
        if let Some(entity) = parse_entity(value, EntityKind::Player) {
            return Some(Entity {
                kind: EntityKind::Player,
                ..entity
            });
        }
        // `"you": "player-42"` — resolve the reference against the entity lists.
        if let Some(id) = value.as_str() {
            if let Some(entity) = find_by_id(root, id) {
                return Some(entity);
            }
        }
    }
    None
}

fn find_by_id(root: &Value, id: &str) -> Option<Entity> {
    for keys in [ENEMY_KEYS, SNOWMAN_KEYS, ENTITY_KEYS] {
        for entity in collect_entities(root, keys, EntityKind::Unknown) {
            if entity.id.as_deref() == Some(id) || entity.name.as_deref() == Some(id) {
                return Some(Entity {
                    kind: EntityKind::Player,
                    ..entity
                });
            }
        }
    }
    None
}

fn parse_entity(value: &Value, default_kind: EntityKind) -> Option<Entity> {
    if value.is_null() || value.is_array() && value.as_array().map(Vec::is_empty).unwrap_or(true) {
        return None;
    }
    let position = payload::point_in(value, X_KEYS, Y_KEYS)?;
    let kind = entity_kind(value).unwrap_or(default_kind);
    let hp = payload::number_in(value, HP_KEYS);
    let dead_flag = payload::bool_in(
        value,
        &[
            "dead",
            "is_dead",
            "eliminated",
            "destroyed",
            "killed",
            "removed",
        ],
    )
    .unwrap_or(false);
    let alive_flag =
        payload::bool_in(value, &["alive", "is_alive", "active", "in_game"]).unwrap_or(true);
    let alive = alive_flag && !dead_flag && hp.map(|hp| hp > 0.0).unwrap_or(true);

    Some(Entity {
        id: payload::string_in(value, &["id", "player_id", "bot_id", "entity_id", "uid"]),
        name: payload::string_in(value, &["name", "nick", "nickname", "title", "login"]),
        kind,
        position,
        hp,
        max_hp: payload::number_in(value, MAX_HP_KEYS),
        alive,
    })
}

fn entity_kind(value: &Value) -> Option<EntityKind> {
    let raw = payload::string_in(value, &["type", "kind", "role", "category", "class"])?;
    let raw = raw.to_ascii_lowercase();
    if raw.contains("boss") {
        Some(EntityKind::Boss)
    } else if raw.contains("snow") {
        Some(EntityKind::Snowman)
    } else if raw.contains("bot") || raw.contains("enemy") || raw.contains("opponent") {
        Some(EntityKind::EnemyBot)
    } else if raw.contains("mob") || raw.contains("monster") || raw.contains("npc") {
        Some(EntityKind::Mob)
    } else if raw.contains("player") || raw.contains("human") || raw.contains("self") {
        Some(EntityKind::Player)
    } else {
        Some(EntityKind::Unknown)
    }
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
        // the payload helpers unwrap `data`/`state`, the parser sees the inner object
        let inner = raw["data"]["state"].clone();
        let state = ArenaState::parse(&inner);
        assert_eq!(state.turn, Some(7));
        assert!(state.is_waiting());
        assert_eq!(state.timer, Some(3.0));
        assert_eq!(state.me.as_ref().map(|me| me.hp), Some(Some(40.0)));
        assert_eq!(state.enemies.len(), 1);
        // a snowman with 0 hp is dead and filtered out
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
        let me = state.me.expect("self");
        assert_eq!(me.position, Point::new(5.0, 5.0));
        assert_eq!(state.enemies.len(), 1);
        assert_eq!(state.enemies[0].id.as_deref(), Some("e1"));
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
    fn detects_finished_matches() {
        let state = ArenaState::parse(&json!({"phase": "match_finished"}));
        assert!(state.is_finished());
        assert!(!state.is_waiting());
    }
}
