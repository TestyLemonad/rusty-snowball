//! Target selection.
//!
//! The bot prefers vulnerable, valuable and close targets. Every candidate gets
//! a score:
//!
//! ```text
//! score = kind_priority                       // 100 bot, 90 boss, 60 snowman, 45 mob
//!       + 40 * (1 - hp_ratio)                 // wounded targets are worth more
//!       + 30 * proximity                      // proximity = 1 / (1 + 4*d/diagonal)
//! ```
//!
//! The highest score wins; the distance is normalised by the arena diagonal so
//! the weights stay meaningful on maps of any size.

use crate::game::geo::Point;
use crate::game::state::{ArenaState, Entity, EntityKind};

/// Weight of the "wounded" bonus.
const VULNERABILITY_WEIGHT: f64 = 40.0;
/// Weight of the proximity bonus.
const PROXIMITY_WEIGHT: f64 = 30.0;

/// A scored candidate.
#[derive(Debug, Clone)]
pub struct TargetChoice<'a> {
    /// The chosen entity.
    pub entity: &'a Entity,
    /// Its score (higher is better).
    pub score: f64,
}

/// Scores a single entity relative to the bot.
pub fn score(state: &ArenaState, entity: &Entity) -> f64 {
    let kind_bonus = match entity.kind {
        // Anything hostile outranks a snowman, but a wounded bot is the best prey.
        EntityKind::Boss => EntityKind::Boss.priority() + 5.0,
        EntityKind::Unknown => EntityKind::Unknown.priority(),
        other => other.priority(),
    };

    let vulnerability = entity.hp_ratio().map(|ratio| 1.0 - ratio).unwrap_or(0.35); // unknown health: assume a small bonus

    let proximity = match state.me.as_ref() {
        Some(me) => {
            let diagonal = state.diagonal().max(1.0);
            1.0 / (1.0 + 4.0 * me.position.distance(entity.position) / diagonal)
        }
        None => 1.0,
    };

    kind_bonus + VULNERABILITY_WEIGHT * vulnerability + PROXIMITY_WEIGHT * proximity
}

/// Picks the best target for this turn.
///
/// The returned reference borrows from `state`, so the caller can keep using
/// the state while planning the shot.
pub fn select_target(state: &ArenaState) -> Option<TargetChoice<'_>> {
    let mut best: Option<TargetChoice<'_>> = None;
    for entity in state.targets() {
        if !is_shootable(state, entity) {
            continue;
        }
        let score = score(state, entity);
        match &best {
            Some(current) if current.score >= score => {}
            _ => best = Some(TargetChoice { entity, score }),
        }
    }
    best
}

/// `true` when the entity is a valid target (alive and not the bot itself).
fn is_shootable(state: &ArenaState, entity: &Entity) -> bool {
    if !entity.alive || entity.kind == EntityKind::Player {
        return false;
    }
    match state.me.as_ref() {
        Some(me) => {
            let same_id = match (&me.id, &entity.id) {
                (Some(left), Some(right)) => left == right,
                _ => false,
            };
            let same_name = match (&me.name, &entity.name) {
                (Some(left), Some(right)) => left == right,
                _ => false,
            };
            !same_id && !same_name && me.position.distance(entity.position) > 0.01
        }
        None => true,
    }
}

/// Distance from the bot to the entity (infinite when the bot is unknown).
pub fn distance_from_me(state: &ArenaState, entity: &Entity) -> f64 {
    state
        .me
        .as_ref()
        .map(|me| me.position.distance(entity.position))
        .unwrap_or(f64::INFINITY)
}

/// Closest enemy among the hostile bots (used for evasion heuristics).
pub fn nearest_enemy(state: &ArenaState) -> Option<(&Entity, f64)> {
    state
        .enemies
        .iter()
        .filter(|entity| entity.alive)
        .map(|entity| (entity, distance_from_me(state, entity)))
        .min_by(|left, right| left.1.total_cmp(&right.1))
}

/// Direction (unit vector) from the bot to the entity.
pub fn aim_direction(state: &ArenaState, entity: &Entity) -> Point {
    match state.me.as_ref() {
        Some(me) => me.position.direction_to(entity.position),
        None => Point::ORIGIN,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn state(value: serde_json::Value) -> ArenaState {
        ArenaState::parse(&value)
    }

    #[test]
    fn prefers_the_closer_enemy_when_health_is_equal() {
        let arena = state(json!({
            "player": {"id": "me", "x": 0, "y": 0, "hp": 100},
            "enemies": [
                {"id": "far", "x": 40, "y": 0, "hp": 100},
                {"id": "near", "x": 5, "y": 0, "hp": 100}
            ],
            "map": {"width": 50, "height": 50}
        }));
        let choice = select_target(&arena).expect("target");
        assert_eq!(choice.entity.id.as_deref(), Some("near"));
    }

    #[test]
    fn prefers_wounded_targets() {
        let arena = state(json!({
            "player": {"id": "me", "x": 0, "y": 0, "hp": 100},
            "enemies": [
                {"id": "healthy", "x": 5, "y": 0, "hp": 100, "max_hp": 100},
                {"id": "wounded", "x": 20, "y": 0, "hp": 5, "max_hp": 100}
            ],
            "map": {"width": 50, "height": 50}
        }));
        let choice = select_target(&arena).expect("target");
        assert_eq!(choice.entity.id.as_deref(), Some("wounded"));
    }

    #[test]
    fn bosses_and_snowmen_are_valid_targets() {
        let arena = state(json!({
            "player": {"id": "me", "x": 0, "y": 0, "hp": 100},
            "enemies": [{"id": "boss", "type": "ice_boss", "x": 10, "y": 0, "hp": 90, "max_hp": 500}],
            "snowmen": [{"id": "snow", "x": 3, "y": 0, "hp": 30}]
        }));
        let choice = select_target(&arena).expect("target");
        // a damaged boss (10% hp) outranks a snowman
        assert_eq!(choice.entity.id.as_deref(), Some("boss"));
        assert_eq!(choice.entity.kind, EntityKind::Boss);
    }

    #[test]
    fn ignores_dead_entities_and_self() {
        let arena = state(json!({
            "you": {"id": "me", "x": 0, "y": 0, "hp": 100},
            "enemies": [
                {"id": "me", "x": 0, "y": 0, "hp": 100},
                {"id": "dead", "x": 2, "y": 0, "hp": 0}
            ]
        }));
        assert!(select_target(&arena).is_none());
    }

    #[test]
    fn scoring_is_monotonic_in_health_and_distance() {
        let arena = state(json!({
            "player": {"id": "me", "x": 0, "y": 0, "hp": 100},
            "enemies": [
                {"id": "a", "x": 5, "y": 0, "hp": 100, "max_hp": 100},
                {"id": "b", "x": 5, "y": 0, "hp": 10, "max_hp": 100},
                {"id": "c", "x": 30, "y": 0, "hp": 100, "max_hp": 100}
            ],
            "map": {"width": 50, "height": 50}
        }));
        let by_id = |id: &str| {
            arena
                .enemies
                .iter()
                .find(|e| e.id.as_deref() == Some(id))
                .expect("entity")
        };
        let (a, b, c) = (by_id("a"), by_id("b"), by_id("c"));
        assert!(score(&arena, b) > score(&arena, a), "wounded wins");
        assert!(score(&arena, a) > score(&arena, c), "closer wins");
        assert!(distance_from_me(&arena, a) < distance_from_me(&arena, c));
    }

    #[test]
    fn nearest_enemy_and_direction() {
        let arena = state(json!({
            "player": {"id": "me", "x": 0, "y": 0, "hp": 100},
            "enemies": [
                {"id": "near", "x": 0, "y": 5, "hp": 100},
                {"id": "far", "x": 30, "y": 0, "hp": 100}
            ]
        }));
        let (nearest, distance) = nearest_enemy(&arena).expect("enemy");
        assert_eq!(nearest.id.as_deref(), Some("near"));
        assert!((distance - 5.0).abs() < 1e-9);
        let direction = aim_direction(&arena, nearest);
        assert!((direction.y - 1.0).abs() < 1e-9);
    }
}
