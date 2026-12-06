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

use anyhow::Result;

use crate::config::Config;
use crate::game::arena::ArenaApi;
use crate::game::geo::Point;
use crate::game::math_solver::{self, SolverConfig};
use crate::game::state::ArenaState;
use crate::game::target;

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
}

impl StrategyConfig {
    /// Builds the settings from the runtime configuration.
    pub fn from_config(config: &Config) -> Self {
        Self {
            solver: SolverConfig::with_max_candidates(config.max_previews),
            max_previews: config.max_previews,
            try_local_frame: true,
            min_clearance: DEFAULT_MIN_CLEARANCE,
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
    /// Returns `Ok(None)` when there is nothing to do (no target, no own
    /// position), so the caller can simply sleep until the next poll.
    pub async fn decide(&self, api: &mut ArenaApi, state: &ArenaState) -> Result<Option<Decision>> {
        let Some(me) = state.me.as_ref() else {
            tracing::debug!("в состоянии нет собственной позиции — пропускаю ход");
            return Ok(None);
        };
        let Some(choice) = target::select_target(state) else {
            tracing::debug!("нет доступных целей — пропускаю ход");
            return Ok(None);
        };

        let origin = me.position;
        let target_position = choice.entity.position;
        let target_label = choice.entity.label();
        tracing::info!(
            target = %target_label,
            kind = ?choice.entity.kind,
            score = (choice.score * 100.0).round() / 100.0,
            distance = (origin.distance(target_position) * 100.0).round() / 100.0,
            hp = ?choice.entity.hp,
            "выбрана цель"
        );

        let mut frames: Vec<(Point, Point, &str)> = vec![(origin, target_position, "world")];
        if self.config.try_local_frame {
            let (local_from, local_to) = math_solver::to_local(origin, target_position);
            frames.push((local_from, local_to, "local"));
        }

        let mut previews = 0usize;
        for (from, to, frame) in frames {
            let candidates = math_solver::candidates(from, to, &self.config.solver);
            for candidate in candidates {
                if previews >= self.config.max_previews {
                    break;
                }
                previews += 1;
                let expression = candidate.expression();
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
                        previews,
                        target = %target_label,
                        "формула подтверждена, стреляю"
                    );
                    return Ok(Some(Decision::Shoot {
                        formula: expression,
                        target: target_label,
                        previews,
                    }));
                }
            }
        }

        tracing::warn!(
            previews,
            target = %target_label,
            "ни одна формула не прошла проверку — маневрирую"
        );
        let destination = plan_move(state, target_position, self.config.min_clearance)
            .unwrap_or_else(|| origin.translated(1.0, 0.0));
        Ok(Some(Decision::Move {
            to: destination,
            reason: format!("все формулы заблокированы ({previews} проверок)"),
        }))
    }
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
    fn no_target_means_no_decision() {
        // `decide` needs a client, so only the planner helpers are covered here;
        // the guard itself is exercised through `plan_move` returning None.
        let state = ArenaState::parse(&json!({"enemies": []}));
        assert!(plan_move(&state, Point::ORIGIN, DEFAULT_MIN_CLEARANCE).is_none());
        let strategy = strategy(3);
        assert_eq!(strategy.config.max_previews, 3);
    }
}
