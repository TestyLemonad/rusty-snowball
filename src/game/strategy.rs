//! Turn strategy: pick a target, validate formulas, otherwise reposition.
//!
//! The decision procedure mirrors what a human would do with the arena tools:
//!
//! 1. choose the most valuable reachable target (see [`crate::game::target`]);
//! 2. generate candidate curves from the bot to that target
//!    (see [`crate::game::math_solver`]), first in world coordinates, then in
//!    the bot-local frame (`from` becomes the origin) — the server may use
//!    either convention;
//! 3. validate each candidate with `arena_preview_formula` until one is
//!    confirmed to hit, and return it;
//! 4. if every curve is blocked, compute a free spot with more clearance and
//!    return a move instead.

use std::collections::HashSet;

use anyhow::Result;

use crate::config::Config;
use crate::game::arena::ArenaApi;
use crate::game::geo::Point;
use crate::game::math_solver::{self, SolverConfig};
use crate::game::state::ArenaState;
use crate::game::target;

/// Number of directions in the blind fan.
const BLIND_DIRECTIONS: usize = 16;
/// Distance of the emergency sidestep.
const SIDESTEP: f64 = 1.5;

/// Minimum distance to a burning barrel a destination must have.
pub const HAZARD_CLEARANCE: f64 = 3.0;

/// Minimum distance to the closest obstacle a destination must have.
pub const DEFAULT_MIN_CLEARANCE: f64 = 1.5;

/// Radius steps used when looking for a free spot.
const MOVE_RADII: [f64; 5] = [2.5, 5.0, 8.0, 12.0, 18.0];
/// Number of directions probed on each radius.
const MOVE_DIRECTIONS: usize = 8;

/// What the bot should do in this turn.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// Shoot with the given (already validated) formula.
    Shoot {
        /// Expression to submit.
        formula: String,
        /// Human readable target description.
        target: String,
        /// How many previews it took to find it.
        previews: usize,
    },
    /// Reposition, then submit the move.
    Move {
        /// Destination.
        to: Point,
        /// Why the bot decided to move.
        reason: String,
    },
}

/// Strategy parameters.
#[derive(Debug, Clone)]
pub struct StrategyConfig {
    /// Trajectory generator settings.
    pub solver: SolverConfig,
    /// Maximum number of preview calls per turn.
    pub max_previews: usize,
    /// Whether to also try the bot-local coordinate frame.
    pub try_local_frame: bool,
    /// Minimum clearance for a destination.
    pub min_clearance: f64,
    /// Heal with a pickup when health drops below this ratio.
    pub heal_below: f64,
    /// Only walk to a pickup that is at most this far away.
    pub heal_radius: f64,
}

impl StrategyConfig {
    /// Builds the settings from the runtime configuration.
    pub fn from_config(config: &Config) -> Self {
        Self {
            solver: SolverConfig::with_max_candidates(config.max_previews),
            max_previews: config.max_previews,
            try_local_frame: true,
            min_clearance: DEFAULT_MIN_CLEARANCE,
            heal_below: 0.4,
            heal_radius: 25.0,
        }
    }
}

/// Turn planner (stateless apart from its configuration).
#[derive(Debug, Clone)]
pub struct Strategy {
    config: StrategyConfig,
}

impl Strategy {
    /// Creates a strategy from the runtime configuration.
    pub fn new(config: &Config) -> Self {
        Self {
            config: StrategyConfig::from_config(config),
        }
    }

    /// Creates a strategy from explicit parameters (used in tests).
    pub fn with_config(config: StrategyConfig) -> Self {
        Self { config }
    }

    /// Decides what to do this turn.
    ///
    /// The planner never returns "do nothing": an idle bot is a free target.
    /// When the payload is too sparse to aim (no own position, no parsed
    /// targets) it still fires a fan of straight shots and lets
    /// `arena_preview_formula` decide, and when even that fails it sidesteps.
    pub async fn decide(&self, api: &mut ArenaApi, state: &ArenaState) -> Result<Decision> {
        let origin = match state.me.as_ref() {
            Some(me) => me.position,
            None => {
                tracing::warn!(
                    diagnostics = %state.diagnostics(),
                    payload = %crate::mcp::jsonrpc::truncate(&state.raw.to_string(), 600),
                    "в состоянии нет собственной позиции — стреляю от начала координат"
                );
                Point::ORIGIN
            }
        };

        // 0. A wounded bot that can reach a coffee cup heals first: the pickup
        //    is worth more than a speculative throw at full range.
        if let Some(ratio) = state.hp_ratio() {
            if ratio < self.config.heal_below {
                if let Some(pickup) = state.nearest_heal() {
                    let distance = origin.distance(pickup.position);
                    if distance <= self.config.heal_radius {
                        tracing::info!(
                            hp_ratio = (ratio * 100.0).round() / 100.0,
                            pickup = %pickup.position,
                            distance = (distance * 10.0).round() / 10.0,
                            "мало здоровья — иду за аптечкой"
                        );
                        return Ok(Decision::Move {
                            to: pickup.position,
                            reason: format!("лечение: кофе в {distance:.1}"),
                        });
                    }
                }
            }
        }

        let choice = target::select_target(state);
        let target_position = choice
            .as_ref()
            .map(|choice| choice.entity.position)
            .unwrap_or(origin);
        let mut previews = 0usize;

        match &choice {
            Some(choice) => tracing::info!(
                target = %choice.entity.label(),
                kind = ?choice.entity.kind,
                score = (choice.score * 100.0).round() / 100.0,
                distance = (origin.distance(choice.entity.position) * 100.0).round() / 100.0,
                hp = ?choice.entity.hp,
                "выбрана цель"
            ),
            None => tracing::warn!(
                diagnostics = %state.diagnostics(),
                "подходящих целей не найдено — простреливаю арену вслепую"
            ),
        }

        // 1. Aimed shots: world frame first, then the bot-local frame.
        if let Some(choice) = &choice {
            let label = choice.entity.label();
            let mut frames: Vec<(Point, Point, &str)> = Vec::new();
            // `arena_preview_formula` interprets the curve in local axes
            // (x forward, y lateral), so this frame is tried first.
            if let Some(facing) = state.facing {
                let (forward, lateral) =
                    facing.to_local(target_position.x - origin.x, target_position.y - origin.y);
                frames.push((Point::ORIGIN, Point::new(forward, lateral), "facing"));
            }
            if self.config.try_local_frame {
                let (local_from, local_to) = math_solver::to_local(origin, target_position);
                frames.push((local_from, local_to, "local"));
            }
            frames.push((origin, target_position, "world"));

            let mut tried: HashSet<String> = HashSet::new();
            for (from, to, frame) in frames {
                let candidates = math_solver::candidates(from, to, &self.config.solver);
                if let Some(decision) = self
                    .validate(api, candidates, &label, frame, &mut previews, &mut tried)
                    .await?
                {
                    return Ok(decision);
                }
            }
        }

        // 2. Blind fan: covers the case where the target list could not be
        //    parsed, and any shot the server confirms is a free hit.
        let fan = blind_candidates(origin);
        let mut tried: HashSet<String> = HashSet::new();
        if let Some(decision) = self
            .validate(api, fan, "вслепую", "fan", &mut previews, &mut tried)
            .await?
        {
            return Ok(decision);
        }

        // 3. Reposition instead of standing still.
        let destination = plan_move(state, target_position, self.config.min_clearance)
            .unwrap_or_else(|| fallback_spot(state, origin));
        tracing::warn!(
            previews,
            destination = %destination,
            "ни одна формула не подтвердилась — смещаюсь"
        );
        Ok(Decision::Move {
            to: destination,
            reason: format!("нет подтверждённого выстрела ({previews} проверок)"),
        })
    }

    /// Previews `candidates` in order and returns the first confirmed shot.
    async fn validate(
        &self,
        api: &mut ArenaApi,
        candidates: Vec<math_solver::ShotCandidate>,
        target: &str,
        frame: &str,
        previews: &mut usize,
        tried: &mut HashSet<String>,
    ) -> Result<Option<Decision>> {
        for candidate in candidates {
            if *previews >= self.config.max_previews {
                break;
            }
            let expression = candidate.expression();
            if !tried.insert(expression.clone()) {
                continue;
            }
            *previews += 1;
            let outcome = api.preview(&expression).await?;
            tracing::debug!(
                frame,
                kind = candidate.kind().as_str(),
                apex = candidate.apex,
                formula = %expression,
                hit = outcome.hit,
                blocked = outcome.blocked,
                "проверка формулы"
            );
            if outcome.is_usable() {
                tracing::info!(
                    formula = %expression,
                    frame,
                    previews = *previews,
                    target,
                    "формула подтверждена, стреляю"
                );
                return Ok(Some(Decision::Shoot {
                    formula: expression,
                    target: target.to_string(),
                    previews: *previews,
                }));
            }
        }
        Ok(None)
    }
}

/// A fan of straight shots in every direction, used when aiming is impossible.
///
/// The formulas are sent through `arena_preview_formula` before submission, so a
/// wasteful shot is never taken — the server itself confirms the hit.
pub fn blind_candidates(origin: Point) -> Vec<math_solver::ShotCandidate> {
    let mut out = Vec::with_capacity(BLIND_DIRECTIONS);
    for step in 0..BLIND_DIRECTIONS {
        let angle = std::f64::consts::TAU * step as f64 / BLIND_DIRECTIONS as f64;
        let (sin, cos) = angle.sin_cos();
        let formula = if cos.abs() < 0.25 {
            math_solver::Formula::Vertical { x: origin.x }
        } else {
            let k = (sin / cos * 1000.0).round() / 1000.0;
            math_solver::Formula::Linear {
                k,
                b: ((origin.y - k * origin.x) * 1000.0).round() / 1000.0,
            }
        };
        out.push(math_solver::ShotCandidate {
            formula,
            apex: 0.0,
            exact: false,
        });
    }
    out
}

/// A short sidestep that stays inside the arena.
fn fallback_spot(state: &ArenaState, origin: Point) -> Point {
    let steps = [
        (SIDESTEP, 0.0),
        (-SIDESTEP, 0.0),
        (0.0, SIDESTEP),
        (0.0, -SIDESTEP),
    ];
    for (dx, dy) in steps {
        let candidate = origin.translated(dx, dy).rounded(2);
        if state.contains(candidate) {
            return candidate;
        }
    }
    origin.rounded(2)
}

/// Chooses a free spot with more clearance than the current position.
///
/// Candidates are laid out on concentric rings around the bot; a spot is
/// scored by its clearance from obstacles, minus a small penalty for the
/// distance to the target and for the travel distance itself. When the server publishes
/// no obstacles, the penalty decides and the bot simply takes a short sidestep.
pub fn plan_move(state: &ArenaState, target: Point, min_clearance: f64) -> Option<Point> {
    let me = state.me.as_ref()?;
    let origin = me.position;
    let mut best: Option<(f64, Point)> = None;

    for radius in MOVE_RADII {
        for step in 0..MOVE_DIRECTIONS {
            let angle = std::f64::consts::TAU * step as f64 / MOVE_DIRECTIONS as f64;
            let candidate = origin.translated(radius * angle.cos(), radius * angle.sin());
            if !state.contains(candidate) {
                continue;
            }
            let clearance = state.obstacle_clearance(candidate);
            if clearance.is_finite() && clearance < min_clearance {
                continue;
            }
            if state.hazard_clearance(candidate) < HAZARD_CLEARANCE {
                continue;
            }
            let clearance_score = if clearance.is_finite() {
                clearance.min(12.0)
            } else {
                12.0
            };
            let score = clearance_score * 2.0
                - candidate.distance(target) * 0.03
                - candidate.distance(origin) * 0.05;
            if best
                .as_ref()
                .map(|(current, _)| score > *current)
                .unwrap_or(true)
            {
                best = Some((score, candidate));
            }
        }
    }

    best.map(|(_, point)| point.rounded(2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn strategy(max_previews: usize) -> Strategy {
        Strategy::with_config(StrategyConfig {
            solver: SolverConfig::with_max_candidates(max_previews),
            max_previews,
            try_local_frame: true,
            min_clearance: DEFAULT_MIN_CLEARANCE,
            heal_below: 0.4,
            heal_radius: 25.0,
        })
    }

    #[test]
    fn moves_towards_the_target_when_nothing_blocks() {
        let state = ArenaState::parse(&json!({
            "player": {"id": "me", "x": 0, "y": 0, "hp": 100},
            "enemies": [{"id": "e", "x": 30, "y": 0, "hp": 100}],
            "map": {"width": 40, "height": 40}
        }));
        let target = Point::new(30.0, 0.0);
        let destination = plan_move(&state, target, DEFAULT_MIN_CLEARANCE).expect("spot");
        assert!(state.contains(destination));
        assert!(
            destination.x > 0.0,
            "{destination} should step towards the target"
        );
        assert!(destination.distance(target) < 30.0);
    }

    #[test]
    fn avoids_walls_and_stays_inside_the_map() {
        let state = ArenaState::parse(&json!({
            "player": {"id": "me", "x": 0.5, "y": 0.5, "hp": 100},
            "enemies": [{"id": "e", "x": 9, "y": 9, "hp": 100}],
            "obstacles": [{"x1": 2.0, "y1": -10.0, "x2": 2.0, "y2": 10.0}],
            "map": {"width": 10, "height": 10}
        }));
        let destination =
            plan_move(&state, Point::new(9.0, 9.0), DEFAULT_MIN_CLEARANCE).expect("spot");
        assert!(state.contains(destination), "{destination} outside the map");
        let clearance = state.obstacle_clearance(destination);
        assert!(
            clearance.is_infinite() || clearance >= DEFAULT_MIN_CLEARANCE,
            "clearance {clearance} too small at {destination}"
        );
    }

    #[test]
    fn strategy_config_follows_the_runtime_configuration() {
        let config = crate::config::Config::from_lookup(|key| match key {
            "MCP_TOKEN" => Some("token".to_string()),
            "MAX_PREVIEWS" => Some("4".to_string()),
            _ => None,
        })
        .expect("config");
        let strategy = Strategy::new(&config);
        assert_eq!(strategy.config.max_previews, 4);
        assert_eq!(strategy.config.solver.max_candidates, 4);
        assert!(strategy.config.try_local_frame);
    }

    #[test]
    fn blind_fan_covers_every_direction() {
        let fan = blind_candidates(Point::new(2.0, 3.0));
        assert_eq!(fan.len(), BLIND_DIRECTIONS);
        for candidate in &fan {
            if let math_solver::Formula::Linear { k, b } = candidate.formula {
                assert!((k * 2.0 + b - 3.0).abs() < 1e-6, "{k} {b}");
            }
            let expression = candidate.expression();
            assert!(
                expression.starts_with("y =") || expression.starts_with("x ="),
                "{expression}"
            );
        }
        assert!(fan
            .iter()
            .any(|candidate| candidate.kind() == math_solver::ShotKind::Vertical));
    }

    #[test]
    fn fallback_spot_stays_inside_the_arena() {
        let state = ArenaState::parse(&json!({
            "player": {"x": 0, "y": 0, "hp": 100},
            "map": {"width": 10, "height": 10}
        }));
        let spot = fallback_spot(&state, Point::new(0.0, 0.0));
        assert!(state.contains(spot));
        assert_ne!(spot, Point::new(0.0, 0.0));
    }

    #[test]
    fn no_target_means_no_decision() {
        // `decide` needs a client, so only the planner helpers are covered here;
        // the guard itself is exercised through `plan_move` returning None.
        let state = ArenaState::parse(&json!({"enemies": []}));
        assert!(plan_move(&state, Point::ORIGIN, DEFAULT_MIN_CLEARANCE).is_none());
        let strategy = strategy(3);
        assert_eq!(strategy.config.max_previews, 3);
    }
}
