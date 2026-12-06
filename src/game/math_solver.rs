//! Trajectory generator.
//!
//! The bot shoots by submitting a mathematical formula that the server
//! evaluates over `x`: the snowball flies along `y = f(x)`. To maximise the
//! chance of a hit we emit a small, diverse family of curves from the bot `(x0,
//! y0)` to the target `(x1, y1)`:
//!
//! * a straight line `y = k*x + b`;
//! * parabolas `y = a*x^2 + b*x + c` with different arc heights, to fly over or
//!   under cover while still passing exactly through the target;
//! * sines `y = line(x) + A*sin(w*x + phi)` with several amplitudes and
//!   frequencies.
//!
//! All curves are exact at both endpoints (the sine variants use a phase that
//! vanishes at `x0` and, optionally, at `x1`), so a verified candidate really
//! intersects the target and the only thing that varies is the path in between.

use crate::game::geo::Point;

/// Shape of a candidate trajectory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShotKind {
    /// `y = k*x + b`.
    Line,
    /// `y = a*x^2 + b*x + c`.
    Parabola,
    /// `y = k*x + b + A*sin(w*x + phi)`.
    Sine,
    /// `x = const` (only for (almost) vertical shots).
    Vertical,
}

impl ShotKind {
    /// Short label for logs.
    pub fn as_str(self) -> &'static str {
        match self {
            ShotKind::Line => "line",
            ShotKind::Parabola => "parabola",
            ShotKind::Sine => "sine",
            ShotKind::Vertical => "vertical",
        }
    }
}

/// A single trajectory that can be printed and evaluated locally.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Formula {
    /// `y = k*x + b`
    Linear {
        /// Slope.
        k: f64,
        /// Intercept.
        b: f64,
    },
    /// `y = a*x^2 + b*x + c`
    Quadratic {
        /// Quadratic coefficient.
        a: f64,
        /// Linear coefficient.
        b: f64,
        /// Constant term.
        c: f64,
    },
    /// `y = k*x + b + amp*sin(freq*x + phase)`
    Sine {
        /// Slope of the base line.
        k: f64,
        /// Intercept of the base line.
        b: f64,
        /// Amplitude.
        amp: f64,
        /// Angular frequency.
        freq: f64,
        /// Phase in radians.
        phase: f64,
    },
    /// `x = value`
    Vertical {
        /// Fixed `x`.
        x: f64,
    },
}

impl Formula {
    /// Shape of this formula.
    pub fn kind(&self) -> ShotKind {
        match self {
            Formula::Linear { .. } => ShotKind::Line,
            Formula::Quadratic { .. } => ShotKind::Parabola,
            Formula::Sine { .. } => ShotKind::Sine,
            Formula::Vertical { .. } => ShotKind::Vertical,
        }
    }

    /// Evaluates `y` at `x` (`None` for vertical shots).
    pub fn eval(&self, x: f64) -> Option<f64> {
        match *self {
            Formula::Linear { k, b } => Some(k * x + b),
            Formula::Quadratic { a, b, c } => Some(a * x * x + b * x + c),
            Formula::Sine {
                k,
                b,
                amp,
                freq,
                phase,
            } => Some(k * x + b + amp * (freq * x + phase).sin()),
            Formula::Vertical { .. } => None,
        }
    }

    /// The expression submitted to `arena_preview_formula` / `arena_submit_turn`.
    pub fn to_expression(&self) -> String {
        match *self {
            Formula::Linear { k, b } => format!("y = {}", poly(&[(k, "*x"), (b, "")])),
            Formula::Quadratic { a, b, c } => {
                format!("y = {}", poly(&[(a, "*x^2"), (b, "*x"), (c, "")]))
            }
            Formula::Sine {
                k,
                b,
                amp,
                freq,
                phase,
            } => {
                let base = poly(&[(k, "*x"), (b, "")]);
                let wave = format!(
                    "{}{}*sin({}*x{})",
                    if amp < 0.0 { "- " } else { "+ " },
                    num(amp.abs()),
                    num(freq),
                    phase_term(phase)
                );
                format!("y = {base} {wave}")
            }
            Formula::Vertical { x } => format!("x = {}", num(x)),
        }
    }
}

/// A candidate with its ranking metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct ShotCandidate {
    /// The formula itself.
    pub formula: Formula,
    /// Extra height above the straight line at the middle of the shot.
    pub apex: f64,
    /// `true` when the curve provably passes through both endpoints.
    pub exact: bool,
}

impl ShotCandidate {
    /// Shape of this candidate.
    pub fn kind(&self) -> ShotKind {
        self.formula.kind()
    }

    /// Expression submitted to the server.
    pub fn expression(&self) -> String {
        self.formula.to_expression()
    }
}

/// Tuning knobs for the generator.
#[derive(Debug, Clone)]
pub struct SolverConfig {
    /// Maximum number of candidates to produce.
    pub max_candidates: usize,
    /// Arc heights (positive = over the straight line, negative = under).
    pub arc_heights: Vec<f64>,
    /// Amplitudes used for the sine family.
    pub sine_amplitudes: Vec<f64>,
    /// Angular frequencies used for the sine family.
    pub sine_frequencies: Vec<f64>,
}

impl Default for SolverConfig {
    fn default() -> Self {
        Self {
            max_candidates: 12,
            arc_heights: vec![6.0, -6.0, 10.0, -10.0, 16.0, -16.0, 24.0],
            sine_amplitudes: vec![2.0, 4.0, 7.0],
            sine_frequencies: vec![0.25, 0.5, 0.9],
        }
    }
}

impl SolverConfig {
    /// Builds the configuration from user settings.
    pub fn with_max_candidates(max_candidates: usize) -> Self {
        Self {
            max_candidates: max_candidates.max(1),
            ..Self::default()
        }
    }
}

/// Builds the ordered candidate list from `from` to `to`.
///
/// Candidates are ordered from "simplest" (a straight line, small arcs) to
/// "most acrobatic", because simple trajectories are the most likely to be
/// accepted by the physics of the arena and cost the fewest previews.
pub fn candidates(from: Point, to: Point, config: &SolverConfig) -> Vec<ShotCandidate> {
    let dx = to.x - from.x;
    let dy = to.y - from.y;
    let mut out: Vec<ShotCandidate> = Vec::new();

    if dx.abs() < 1e-6 {
        // (Almost) vertical shot: `y = f(x)` cannot express it.
        out.push(ShotCandidate {
            formula: Formula::Vertical { x: from.x },
            apex: 0.0,
            exact: false,
        });
        // ... but a very steep line is still worth trying.
        let steep = dy.signum() * 1_000.0;
        out.push(ShotCandidate {
            formula: Formula::Linear {
                k: steep,
                b: from.y - steep * from.x,
            },
            apex: 0.0,
            exact: false,
        });
        out.truncate(config.max_candidates.max(1));
        return out;
    }

    let k = dy / dx;
    let b = from.y - k * from.x;
    out.push(ShotCandidate {
        formula: Formula::Linear { k, b },
        apex: 0.0,
        exact: true,
    });

    // Parabolas: exact at both endpoints, arc height h in the middle.
    for &h in &config.arc_heights {
        let (a, bb, c) = quadratic_with_arc(from, to, h);
        out.push(ShotCandidate {
            formula: Formula::Quadratic { a, b: bb, c },
            apex: h,
            exact: true,
        });
    }

    // Sines, "locked" flavour first: the half-wave vanishes at the start AND at
    // the target, so the shot lands exactly on the target for any amplitude or
    // frequency we pick.
    for (index, &amp) in config.sine_amplitudes.iter().enumerate() {
        let sign = if index % 2 == 0 { 1.0 } else { -1.0 };
        let waves = 1.0 + index as f64;
        let locked_freq = std::f64::consts::PI * waves / dx.abs();
        out.push(ShotCandidate {
            formula: Formula::Sine {
                k,
                b,
                amp: sign * amp,
                freq: locked_freq,
                phase: -locked_freq * from.x,
            },
            apex: sign * amp,
            exact: true,
        });
    }

    // ... and then the literal form from the specification,
    // `y = line(x) + A*sin(w*x)`: it starts on the line but may shift the
    // impact point a little, so it goes last.
    for (index, &amp) in config.sine_amplitudes.iter().enumerate() {
        for (freq_index, &freq) in config.sine_frequencies.iter().enumerate() {
            let sign = if (index + freq_index) % 2 == 0 {
                1.0
            } else {
                -1.0
            };
            out.push(ShotCandidate {
                formula: Formula::Sine {
                    k,
                    b,
                    amp: sign * amp,
                    freq,
                    phase: -freq * from.x,
                },
                apex: sign * amp,
                exact: false,
            });
        }
    }

    out.truncate(config.max_candidates.max(1));
    out
}

/// Parabola through `from` and `to` whose midpoint is `arc` above the chord.
///
/// Returns `(a, b, c)` for `y = a*x^2 + b*x + c`.
pub fn quadratic_with_arc(from: Point, to: Point, arc: f64) -> (f64, f64, f64) {
    let dx = to.x - from.x;
    if dx.abs() < 1e-9 {
        return (0.0, 0.0, from.y);
    }
    let k = (to.y - from.y) / dx;
    let b0 = from.y - k * from.x;
    // s(x) = -4(x - x0)(x - x1) / d^2 equals 1 at the midpoint and 0 at the ends.
    let scale = -4.0 * arc / (dx * dx);
    let a = scale;
    let b = k - scale * (from.x + to.x);
    let c = b0 + scale * from.x * to.x;
    (a, b, c)
}

/// Converts a world-space shot into the bot-local frame (`from` becomes origin).
pub fn to_local(from: Point, to: Point) -> (Point, Point) {
    (Point::ORIGIN, Point::new(to.x - from.x, to.y - from.y))
}

/// Formats `coefficient`s into a polynomial body such as `0.5*x^2 - 2*x + 1`.
fn poly(terms: &[(f64, &str)]) -> String {
    let mut out = String::new();
    for &(coefficient, variable) in terms {
        if coefficient.abs() < 5e-5 {
            continue;
        }
        let magnitude = num(coefficient.abs());
        let body = if variable.is_empty() {
            magnitude
        } else if magnitude == "1" {
            // `1*x` reads better as `x`
            variable.trim_start_matches('*').to_string()
        } else {
            format!("{magnitude}{variable}")
        };
        if out.is_empty() {
            if coefficient < 0.0 {
                out.push('-');
                out.push_str(&body);
            } else {
                out.push_str(&body);
            }
        } else if coefficient < 0.0 {
            out.push_str(" - ");
            out.push_str(&body);
        } else {
            out.push_str(" + ");
            out.push_str(&body);
        }
    }
    if out.is_empty() {
        out.push('0');
    }
    out
}

/// Formats the phase constant of a sine, keeping the expression tidy.
fn phase_term(phase: f64) -> String {
    if phase.abs() < 5e-5 {
        String::new()
    } else if phase < 0.0 {
        format!(" - {}", num(phase.abs()))
    } else {
        format!(" + {}", num(phase))
    }
}

/// Compact number formatting: `2`, `2.5`, `-0.375`, never `2.5000`.
fn num(value: f64) -> String {
    let mut text = format!("{value:.4}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if text == "-0" {
        "0".to_string()
    } else {
        text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> SolverConfig {
        SolverConfig::default()
    }

    #[test]
    fn straight_line_is_first_and_exact() {
        let from = Point::new(0.0, 0.0);
        let to = Point::new(10.0, 5.0);
        let list = candidates(from, to, &cfg());
        assert!(!list.is_empty());
        let first = &list[0];
        assert_eq!(first.kind(), ShotKind::Line);
        let formula = first.formula;
        assert!((formula.eval(from.x).expect("y") - from.y).abs() < 1e-9);
        assert!((formula.eval(to.x).expect("y") - to.y).abs() < 1e-9);
        assert_eq!(first.expression(), "y = 0.5*x");
    }

    #[test]
    fn parabolas_hit_both_endpoints_and_reach_the_requested_arc() {
        let from = Point::new(-4.0, 2.0);
        let to = Point::new(6.0, 8.0);
        for arc in [6.0, -6.0, 16.0] {
            let (a, b, c) = quadratic_with_arc(from, to, arc);
            let formula = Formula::Quadratic { a, b, c };
            let start = formula.eval(from.x).expect("y");
            let end = formula.eval(to.x).expect("y");
            assert!((start - from.y).abs() < 1e-9, "start {start}");
            assert!((end - to.y).abs() < 1e-9, "end {end}");
            let mid = from.midpoint(to).x;
            let chord = from.y + (to.y - from.y) * (mid - from.x) / (to.x - from.x);
            let apex = formula.eval(mid).expect("y") - chord;
            assert!((apex - arc).abs() < 1e-6, "apex {apex} != {arc}");
        }
    }

    #[test]
    fn exact_candidates_pass_through_both_endpoints() {
        let from = Point::new(1.0, -2.0);
        let to = Point::new(9.0, 4.0);
        let wide = SolverConfig {
            max_candidates: 64,
            ..cfg()
        };
        let list = candidates(from, to, &wide);
        let exact: Vec<_> = list.iter().filter(|candidate| candidate.exact).collect();
        assert!(exact.len() > 8, "expected a family of exact curves");
        for candidate in exact {
            let start = candidate.formula.eval(from.x).expect("y");
            let end = candidate.formula.eval(to.x).expect("y");
            assert!(
                (start - from.y).abs() < 1e-6,
                "start {start} for {:?}",
                candidate.formula
            );
            assert!(
                (end - to.y).abs() < 1e-6,
                "end {end} for {:?}",
                candidate.formula
            );
        }
        let sines = list
            .iter()
            .filter(|candidate| candidate.kind() == ShotKind::Sine)
            .count();
        assert!(sines >= 3, "expected sine candidates, got {sines}");
    }

    #[test]
    fn candidate_list_is_bounded_and_diverse() {
        let list = candidates(Point::new(0.0, 0.0), Point::new(20.0, 0.0), &cfg());
        assert_eq!(list.len(), cfg().max_candidates);
        let kinds: std::collections::HashSet<_> =
            list.iter().map(|candidate| candidate.kind()).collect();
        assert!(kinds.contains(&ShotKind::Line));
        assert!(kinds.contains(&ShotKind::Parabola));
        assert!(kinds.contains(&ShotKind::Sine));

        let tiny = candidates(
            Point::new(0.0, 0.0),
            Point::new(5.0, 5.0),
            &SolverConfig::with_max_candidates(3),
        );
        assert_eq!(tiny.len(), 3);
    }

    #[test]
    fn vertical_shots_are_supported() {
        let list = candidates(Point::new(3.0, 0.0), Point::new(3.0, 10.0), &cfg());
        assert_eq!(list[0].kind(), ShotKind::Vertical);
        assert_eq!(list[0].expression(), "x = 3");
        assert_eq!(list[0].formula.eval(1.0), None);
        assert_eq!(list[1].kind(), ShotKind::Line);
    }

    #[test]
    fn expressions_are_clean() {
        let list = candidates(Point::new(0.0, 0.0), Point::new(10.0, -4.0), &cfg());
        for candidate in &list {
            let expression = candidate.expression();
            assert!(expression.starts_with("y = "), "{expression}");
            assert!(!expression.contains("+ -"), "{expression}");
            assert!(!expression.contains("--"), "{expression}");
            assert!(!expression.contains("nan"), "{expression}");
            assert!(!expression.contains("inf"), "{expression}");
            assert!(!expression.contains(".0000"), "{expression}");
        }
    }

    #[test]
    fn negative_numbers_render_without_double_signs() {
        assert_eq!(
            Formula::Quadratic {
                a: -0.25,
                b: -2.0,
                c: 1.5
            }
            .to_expression(),
            "y = -0.25*x^2 - 2*x + 1.5"
        );
        assert_eq!(Formula::Linear { k: 0.0, b: 0.0 }.to_expression(), "y = 0");
        assert_eq!(
            Formula::Sine {
                k: 1.0,
                b: 0.0,
                amp: -3.0,
                freq: 0.5,
                phase: -1.25
            }
            .to_expression(),
            "y = x - 3*sin(0.5*x - 1.25)"
        );
    }

    #[test]
    fn local_frame_rebases_the_target() {
        let (origin, target) = to_local(Point::new(4.0, 5.0), Point::new(10.0, 1.0));
        assert_eq!(origin, Point::ORIGIN);
        assert_eq!(target, Point::new(6.0, -4.0));
    }
}
