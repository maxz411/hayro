//! Hit distances measured against what the appearance draws.
use hayro_edit::{Annotation, Kind};
use kurbo::{Point, Rect};

fn pt(x: f64, y: f64) -> Point {
    Point::new(x, y)
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-2
}

/// A 100 × 20 quad from (0, 0) to (100, 20).
fn markup(kind: Kind) -> Annotation {
    Annotation {
        quads: vec![[pt(0., 20.), pt(100., 20.), pt(0., 0.), pt(100., 0.)]],
        ..Annotation::new(kind, [1., 0., 0.])
    }
}

#[test]
fn highlight_is_zero_inside_its_quads() {
    let a = markup(Kind::Highlight);
    assert_eq!(a.distance(pt(50., 10.)), 0.);
    assert!(close(a.distance(pt(50., 25.)), 5.));
    assert!(close(a.distance(pt(103., 24.)), 5.));
}

#[test]
fn underline_and_strike_out_measure_to_their_line() {
    // The quad is 20 tall, so both lines are 1.4 wide; underline at 0.84 of the
    // way down (y = 3.2), strike-out at 0.58 (y = 8.4).
    let under = markup(Kind::Underline);
    assert_eq!(under.distance(pt(50., 3.2)), 0.);
    assert!(close(under.distance(pt(50., 13.2)), 10. - 0.7));
    let strike = markup(Kind::StrikeOut);
    assert_eq!(strike.distance(pt(50., 8.4)), 0.);
    assert!(close(strike.distance(pt(50., 18.4)), 10. - 0.7));
    // Past the end of the line.
    assert!(close(strike.distance(pt(110., 8.4)), 10. - 0.7));
}

#[test]
fn ink_measures_to_the_smoothed_path() {
    let a = Annotation {
        ink: vec![vec![pt(0., 0.), pt(50., 50.), pt(100., 0.)]],
        width: 4.,
        ..Annotation::new(Kind::Ink, [0., 0., 1.])
    };
    // A curve from (0, 0) to the midpoint (75, 25), pulled toward (50, 50),
    // then a line to (100, 0). Its middle is at (43.75, 31.25).
    assert_eq!(a.distance(pt(43.75, 31.25)), 0.);
    assert!(a.distance(pt(50., 50.)) > 10.);
    // The line is 2 wide on either side.
    assert!(close(a.distance(pt(100., 10.)), 50_f64.sqrt() - 2.));

    let dot = Annotation {
        ink: vec![vec![pt(10., 10.)]],
        width: 2.,
        ..Annotation::new(Kind::Ink, [0., 0., 1.])
    };
    assert!(close(dot.distance(pt(13., 14.)), 4.));
}

#[test]
fn note_is_zero_inside_its_rect() {
    let a = Annotation {
        rect: Rect::new(10., 30., 30., 10.),
        ..Annotation::new(Kind::Text, [1., 1., 0.])
    };
    assert_eq!(a.distance(pt(20., 20.)), 0.);
    assert!(close(a.distance(pt(33., 34.)), 5.));
    assert_eq!(
        Annotation::new(Kind::Ink, [0.; 3]).distance(pt(0., 0.)),
        f64::INFINITY
    );
}

#[test]
fn contains_is_the_marked_area() {
    for kind in [Kind::Highlight, Kind::Underline, Kind::StrikeOut] {
        let a = markup(kind);
        // Inside the quad but well away from an underline's line.
        assert!(a.contains(pt(50., 18.)), "{kind:?}");
        assert!(!a.contains(pt(50., 21.)), "{kind:?}");
    }
    let note = Annotation {
        rect: Rect::new(10., 10., 30., 30.),
        ..Annotation::new(Kind::Text, [1., 1., 0.])
    };
    assert!(note.contains(pt(20., 20.)) && !note.contains(pt(31., 20.)));
    let ink = Annotation {
        ink: vec![vec![pt(0., 0.), pt(100., 0.)]],
        width: 4.,
        ..Annotation::new(Kind::Ink, [0., 0., 1.])
    };
    assert!(!ink.contains(pt(50., 0.)));
}
