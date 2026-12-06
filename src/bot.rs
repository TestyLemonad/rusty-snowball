//! The autonomous loop: join, read state, decide, submit, repeat.
//!
//! Every network call goes through [`RetryPolicy`] (exponential backoff with
//! jitter) and every iteration is error isolated: a single failed turn logs a
//! warning and the bot continues with the next poll instead of dying.

use anyhow::Result;

use crate::config::Config;
use crate::game::arena::ArenaApi;
use crate::game::geo::Point;
use crate::game::state::ArenaState;
use crate::game::strategy::{Decision, Strategy};
use crate::retry::{BoxOp, RetryPolicy};

/// Outcome of a single loop iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// An action was submitted to the server.
    Played,
    /// Nothing was submitted (waiting in the lobby, dry run, reconnect).
    Idle,
}

/// The bot state machine.
pub struct Bot {
    config: Config,
    api: ArenaApi,
    strategy: Strategy,
    retry: RetryPolicy,
    turns_played: u64,
    rejoins: u64,
    /// `arena_respawn` is preferred over a fresh join when the bot is knocked out.
    can_respawn: bool,
}

impl Bot {
    /// Prepares the bot (no network activity yet).
    pub fn new(config: Config) -> Result<Self> {
        Ok(Self {
            api: ArenaApi::new(&config)?,
            strategy: Strategy::new(&config),
            retry: RetryPolicy::new(config.retry),
            config,
            turns_played: 0,
            rejoins: 0,
            can_respawn: false,
        })
    }

    /// Runs until the turn limit (when set) or forever.
    pub async fn run(mut self) -> Result<()> {
        self.handshake().await?;
        self.join().await?;

        tracing::info!(
            poll_interval_ms = self.config.poll_interval.as_millis() as u64,
            max_turns = ?self.config.max_turns,
            dry_run = self.config.dry_run,
            "игровой цикл запущен"
        );

        loop {
            if let Some(limit) = self.config.max_turns {
                if self.turns_played >= limit {
                    tracing::info!(
                        turns_played = self.turns_played,
                        rejoins = self.rejoins,
                        "достигнут лимит ходов MAX_TURNS — завершаю работу"
                    );
                    break;
                }
            }

            match self.step().await {
                Ok(Step::Played) => self.turns_played += 1,
                Ok(Step::Idle) => {}
                Err(err) => {
                    tracing::warn!(error = %format!("{err:#}"), "итерация завершилась ошибкой");
                }
            }

            tokio::time::sleep(self.config.poll_interval).await;
        }

        let (aims, hits) = self.api.statistics();
        tracing::info!(
            turns_played = self.turns_played,
            previews = aims,
            confirmed_hits = hits,
            "бот остановлен"
        );
        Ok(())
    }

    /// `initialize` + `tools/list` (+ informational leaderboard).
    async fn handshake(&mut self) -> Result<()> {
        let tools = self
            .with_retry("initialize", |api| {
                Box::pin(async move { api.handshake().await })
            })
            .await?;
        self.api.apply_tools(&tools);
        self.can_respawn = tools.iter().any(|tool| tool.name == "arena_respawn");
        tracing::info!(
            tools = tools.len(),
            names = %tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>().join(", "),
            session = self.api.session_id().unwrap_or("<нет>"),
            respawn = self.can_respawn,
            "рукопожатие MCP завершено"
        );

        let leaderboard = self
            .with_retry("arena_leaderboard", |api| {
                Box::pin(async move { api.leaderboard().await })
            })
            .await;
        match leaderboard {
            Ok(table) => tracing::debug!(table = %trim(&table, 800), "таблица лидеров"),
            Err(err) => tracing::debug!(error = %format!("{err:#}"), "таблица лидеров недоступна"),
        }
        Ok(())
    }

    /// Joins (or re-joins) the arena.
    async fn join(&mut self) -> Result<()> {
        self.rejoins += 1;
        self.with_retry("arena_join", |api| {
            Box::pin(async move { api.join().await })
        })
        .await?;
        tracing::info!(rejoins = self.rejoins, "бот на арене");
        Ok(())
    }

    /// One iteration of the game loop.
    async fn step(&mut self) -> Result<Step> {
        let state = self
            .with_retry("arena_state", |api| {
                Box::pin(async move { api.state().await })
            })
            .await?;
        log_state(&state);

        if !state.is_alive() || state.is_finished() {
            tracing::warn!(
                alive = state.is_alive(),
                phase = state.phase.as_deref().unwrap_or(""),
                respawn = self.can_respawn,
                "бот выбыл или матч завершён — переподключаюсь"
            );
            if self.can_respawn {
                self.with_retry("arena_respawn", |api| {
                    Box::pin(async move { api.respawn().await })
                })
                .await?;
                self.rejoins += 1;
            } else {
                self.join().await?;
            }
            return Ok(Step::Idle);
        }

        if state.is_waiting() {
            tracing::debug!(
                phase = state.phase.as_deref().unwrap_or(""),
                timer = ?state.timer,
                "арена ждёт соперника"
            );
            return Ok(Step::Idle);
        }

        // The planner never returns "nothing to do": standing still while the
        // opponent shoots is the worst possible answer to a sparse payload.
        let decision = self.strategy.decide(&mut self.api, &state).await?;

        if self.config.dry_run {
            tracing::info!(decision = %describe(&decision), "DRY_RUN: действие не отправлено");
            return Ok(Step::Idle);
        }

        match decision {
            Decision::Shoot { formula, .. } => {
                self.with_retry("submit_shot", |api| {
                    let formula = formula.clone();
                    Box::pin(async move { api.submit_shot(&formula).await })
                })
                .await?;
            }
            Decision::Move { to, .. } => {
                self.with_retry("submit_move", |api| {
                    Box::pin(async move {
                        api.move_to(to).await?;
                        api.submit_move(to).await
                    })
                })
                .await?;
            }
        }

        Ok(Step::Played)
    }

    /// Runs `op` with exponential backoff against the arena API.
    async fn with_retry<T, F>(&mut self, label: &str, op: F) -> Result<T>
    where
        F: for<'a> FnMut(&'a mut ArenaApi) -> BoxOp<'a, T>,
    {
        let retry = self.retry;
        retry.run(label, &mut self.api, op).await
    }
}

fn describe(decision: &Decision) -> String {
    match decision {
        Decision::Shoot {
            formula,
            target,
            previews,
        } => format!("выстрел по {target}: {formula} (проверок: {previews})"),
        Decision::Move { to, reason } => format!("перемещение в {to}: {reason}"),
    }
}

fn log_state(state: &ArenaState) {
    let me = state.me.as_ref();
    tracing::info!(
        turn = ?state.turn,
        phase = state.phase.as_deref().unwrap_or(""),
        timer = ?state.timer,
        position = me.map(|me| me.position.to_string()).unwrap_or_default(),
        hp = ?me.and_then(|me| me.hp),
        enemies = state.enemies.len(),
        snowmen = state.snowmen.len(),
        obstacles = state.obstacles.len(),
        "состояние арены"
    );
    if let Some(result) = state.raw.get("last_result") {
        tracing::debug!(result = %trim(result, 600), "результат прошлого хода");
    }
    if state.is_spectator() {
        tracing::warn!(
            diagnostics = %state.diagnostics(),
            payload = %trim(&state.raw, 800),
            "не удалось разобрать собственного игрока в arena_state"
        );
    } else if state.targets().count() == 0 {
        tracing::warn!(
            diagnostics = %state.diagnostics(),
            payload = %trim(&state.raw, 800),
            "в arena_state не найдено ни одной цели"
        );
    }
    if tracing::enabled!(tracing::Level::DEBUG) {
        for entity in state.targets() {
            tracing::debug!(
                target = %entity.label(),
                kind = ?entity.kind,
                position = %entity.position,
                "цель в поле зрения"
            );
        }
    }
}

fn trim(value: &serde_json::Value, limit: usize) -> String {
    crate::mcp::jsonrpc::truncate(&value.to_string(), limit)
}

/// Convenience for tests and manual runs: moves towards `to` from `from`.
pub fn sidestep(from: Point, to: Point, distance: f64) -> Point {
    let direction = from.direction_to(to);
    from.step(direction, distance)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions_are_human_readable() {
        let shoot = Decision::Shoot {
            formula: "y = 0.5*x".into(),
            target: "Frost[30hp]".into(),
            previews: 3,
        };
        let text = describe(&shoot);
        assert!(text.contains("Frost[30hp]"), "{text}");
        assert!(text.contains("y = 0.5*x"), "{text}");

        let mov = Decision::Move {
            to: Point::new(1.0, 2.0),
            reason: "blocked".into(),
        };
        assert!(describe(&mov).contains("(1.00, 2.00)"));
    }

    #[test]
    fn sidestep_moves_along_the_aim_direction() {
        let from = Point::new(0.0, 0.0);
        let to = Point::new(10.0, 0.0);
        assert_eq!(sidestep(from, to, 2.0), Point::new(2.0, 0.0));
        assert_eq!(sidestep(from, from, 2.0), from);
    }

    #[test]
    fn bot_is_constructed_from_configuration() {
        let config = crate::config::Config::from_lookup(|key| match key {
            "MCP_TOKEN" => Some("token".to_string()),
            "MAX_TURNS" => Some("2".to_string()),
            _ => None,
        })
        .expect("config");
        let bot = Bot::new(config).expect("bot");
        assert_eq!(bot.turns_played, 0);
        assert_eq!(bot.rejoins, 0);
        assert_eq!(bot.config.max_turns, Some(2));
    }
}
