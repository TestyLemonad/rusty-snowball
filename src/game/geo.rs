//! Small geometry primitives shared by the state parser and the strategy.

use std::fmt;
use std::ops::{Add, Sub};

/// A point on the arena plane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    /// Horizontal coordinate.
    pub x: f64,
    /// Vertical coordinate.
    pub y: f64,
}

impl Point {
    /// The origin `(0, 0)`.
    pub const ORIGIN: Point = Point { x: 0.0, y: 0.0 };

    /// Creates a point.
    pub fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    /// Euclidean distance to another point.
    pub fn distance(self, other: Point) -> f64 {
        let dx = self.x - other.x;
        let dy = self.y - other.y;
        dx.hypot(dy)
    }

    /// Moves the point by the given delta.
    pub fn translated(self, dx: f64, dy: f64) -> Point {
        Point::new(self.x + dx, self.y + dy)
    }

    /// Midpoint between two points.
    pub fn midpoint(self, other: Point) -> Point {
        Point::new((self.x + other.x) / 2.0, (self.y + other.y) / 2.0)
    }

    /// Unit vector pointing from `self` to `other` (zero vector when equal).
    pub fn direction_to(self, other: Point) -> Point {
        let delta = other - self;
        let length = delta.x.hypot(delta.y);
        if length < f64::EPSILON {
            Point::ORIGIN
        } else {
            Point::new(delta.x / length, delta.y / length)
        }
    }

    /// Point offset from `self` along `direction` by `distance`.
    pub fn step(self, direction: Point, distance: f64) -> Point {
        Point::new(
            self.x + direction.x * distance,
            self.y + direction.y * distance,
        )
    }

    /// Rounds both coordinates to `decimals` places (useful for logs).
    pub fn rounded(self, decimals: u32) -> Point {
        let factor = 10f64.powi(decimals as i32);
        Point::new(
            (self.x * factor).round() / factor,
            (self.y * factor).round() / factor,
        )
    }
}

impl fmt::Display for Point {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({:.2}, {:.2})", self.x, self.y)
    }
}

impl Add for Point {
    type Output = Point;

    fn add(self, other: Point) -> Point {
        Point::new(self.x + other.x, self.y + other.y)
    }
}

impl Sub for Point {
    type Output = Point;

    fn sub(self, other: Point) -> Point {
        Point::new(self.x - other.x, self.y - other.y)
    }
}

/// A straight segment; a zero-length segment represents a single point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Segment {
    /// First endpoint.
    pub a: Point,
    /// Second endpoint.
    pub b: Point,
}

impl Segment {
    /// Builds a segment.
    pub fn new(a: Point, b: Point) -> Self {
        Self { a, b }
    }

    /// A degenerate segment at `point`.
    pub fn point(point: Point) -> Self {
        Self { a: point, b: point }
    }

    /// Distance from `p` to the closest point of the segment.
    pub fn distance_to(&self, p: Point) -> f64 {
        distance_point_to_segment(p, self.a, self.b)
    }

    /// Segment length.
    pub fn length(&self) -> f64 {
        self.a.distance(self.b)
    }
}

/// Distance between a point and a segment (degenerate segments are points).
pub fn distance_point_to_segment(p: Point, a: Point, b: Point) -> f64 {
    let ab = b - a;
    let length_sq = ab.x * ab.x + ab.y * ab.y;
    if length_sq < f64::EPSILON {
        return p.distance(a);
    }
    let ap = p - a;
    let t = ((ap.x * ab.x + ap.y * ab.y) / length_sq).clamp(0.0, 1.0);
    let projection = Point::new(a.x + ab.x * t, a.y + ab.y * t);
    p.distance(projection)
}

/// An obstacle, approximated by the segments of its outline.
#[derive(Debug, Clone, PartialEq)]
pub struct Obstacle {
    /// Segments describing the obstacle.
    pub segments: Vec<Segment>,
    /// Optional label from the server (`wall`, `rock`, …).
    pub label: Option<String>,
}

impl Obstacle {
    /// Builds an obstacle from a single point.
    pub fn from_point(point: Point) -> Self {
        Self {
            segments: vec![Segment::point(point)],
            label: None,
        }
    }

    /// Distance from `point` to the closest part of the obstacle.
    ///
    /// Returns [`f64::INFINITY`] for an obstacle without geometry.
    pub fn clearance(&self, point: Point) -> f64 {
        self.segments
            .iter()
            .map(|segment| segment.distance_to(point))
            .fold(f64::INFINITY, f64::min)
    }

    /// Center of the obstacle's bounding box (used for map heuristics).
    pub fn center(&self) -> Option<Point> {
        let first = self.segments.first()?;
        let (mut min_x, mut max_x) = (first.a.x, first.a.x);
        let (mut min_y, mut max_y) = (first.a.y, first.a.y);
        for segment in &self.segments {
            for point in [segment.a, segment.b] {
                min_x = min_x.min(point.x);
                max_x = max_x.max(point.x);
                min_y = min_y.min(point.y);
                max_y = max_y.max(point.y);
            }
        }
        Some(Point::new((min_x + max_x) / 2.0, (min_y + max_y) / 2.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distances_and_directions() {
        let a = Point::new(0.0, 0.0);
        let b = Point::new(3.0, 4.0);
        assert!((a.distance(b) - 5.0).abs() < 1e-9);
        assert_eq!(a.midpoint(b), Point::new(1.5, 2.0));
        assert_eq!(a.direction_to(a), Point::ORIGIN);

        let direction = a.direction_to(b);
        assert!((direction.x - 0.6).abs() < 1e-9);
        assert!((direction.y - 0.8).abs() < 1e-9);
        assert_eq!(a.step(direction, 10.0).rounded(2), Point::new(6.0, 8.0));
    }

    #[test]
    fn point_to_segment_distance() {
        let a = Point::new(0.0, 0.0);
        let b = Point::new(10.0, 0.0);
        // perpendicular projection
        assert!((distance_point_to_segment(Point::new(5.0, 3.0), a, b) - 3.0).abs() < 1e-9);
        // clamped to the endpoint
        assert!((distance_point_to_segment(Point::new(-4.0, 0.0), a, b) - 4.0).abs() < 1e-9);
        // degenerate segment behaves like a point
        assert!((distance_point_to_segment(Point::new(3.0, 4.0), a, a) - 5.0).abs() < 1e-9);
    }

    #[test]
    fn obstacle_clearance_and_center() {
        let obstacle = Obstacle {
            segments: vec![
                Segment::new(Point::new(0.0, 0.0), Point::new(4.0, 0.0)),
                Segment::new(Point::new(4.0, 0.0), Point::new(4.0, 4.0)),
            ],
            label: Some("wall".into()),
        };
        assert!((obstacle.clearance(Point::new(2.0, 1.0)) - 1.0).abs() < 1e-9);
        assert_eq!(obstacle.center(), Some(Point::new(2.0, 2.0)));

        let empty = Obstacle {
            segments: Vec::new(),
            label: None,
        };
        assert!(empty.clearance(Point::new(0.0, 0.0)).is_infinite());
        assert!(empty.center().is_none());
    }

    #[test]
    fn display_is_readable() {
        assert_eq!(Point::new(1.234, -5.678).to_string(), "(1.23, -5.68)");
    }
}
