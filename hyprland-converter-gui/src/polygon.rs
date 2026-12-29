//! Faces with more than three corners.
//!
//! The readers cut such a face into a fan around its first corner, which is
//! right for the convex ones (nearly all) and wrong for a concave one: the fan
//! covers parts outside the face and leaves parts out. `retriangulate` finds out
//! which it is, and cuts a concave face into triangles that cover exactly its
//! area, keeping the direction of its winding.

const MOST_CORNERS: usize = 4096;

/// The triangles of a face with the corners `points`, as numbers into
/// `points`, when the fan around the first corner would be wrong. `None` when
/// the fan is right, the face has no area to speak of, or it has so many corners
/// that this could take minutes.
pub fn retriangulate(points: &[[f32; 3]]) -> Option<Vec<[u32; 3]>> {
    let count = points.len();
    if !(4..=MOST_CORNERS).contains(&count) {
        return None;
    }
    if bends_one_way(points) {
        return None;
    }
    let point = |n: usize| points[if n >= count { n - count } else { n }].map(f64::from);

    // Newell's normal: the direction of the face, even if it is bent a little.
    let mut normal = [0.0_f64; 3];
    for n in 0..count {
        let (a, b) = (point(n), point(n + 1));
        normal[0] += (a[1] - b[1]) * (a[2] + b[2]);
        normal[1] += (a[2] - b[2]) * (a[0] + b[0]);
        normal[2] += (a[0] - b[0]) * (a[1] + b[1]);
    }
    let axis = (0..3)
        .max_by(|a, b| normal[*a].abs().total_cmp(&normal[*b].abs()))
        .unwrap_or(2);
    if !normal[axis].is_finite() || normal[axis] == 0.0 {
        return None;
    }
    // Flat on the plane that is seen most, turned so that the face winds
    // counterclockwise.
    let (u, v) = [(1, 2), (2, 0), (0, 1)][axis];
    let sign = normal[axis].signum();
    let flat_point = |n: usize| {
        let p = point(n);
        [p[u], p[v] * sign]
    };
    let turn_of = |a: [f64; 2], b: [f64; 2], c: [f64; 2]| {
        (b[0] - a[0]) * (c[1] - b[1]) - (b[1] - a[1]) * (c[0] - b[0])
    };
    // Nothing is made for the common case, a face that bends one way only.
    if (0..count).all(|n| turn_of(flat_point(n), flat_point(n + 1), flat_point(n + 2)) >= 0.0) {
        return None;
    }
    let flat: Vec<[f64; 2]> = (0..count).map(flat_point).collect();
    let turn = |a: usize, b: usize, c: usize| turn_of(flat[a], flat[b], flat[c]);

    let inside = |p: usize, a: usize, b: usize, c: usize| {
        // On the left of all three edges, or on them.
        let same = |q: usize, r: usize| flat[q] == flat[r];
        if same(p, a) || same(p, b) || same(p, c) {
            return false;
        }
        let side = |from: usize, to: usize| {
            (flat[to][0] - flat[from][0]) * (flat[p][1] - flat[from][1])
                - (flat[to][1] - flat[from][1]) * (flat[p][0] - flat[from][0])
        };
        side(a, b) >= 0.0 && side(b, c) >= 0.0 && side(c, a) >= 0.0
    };

    let mut left: Vec<usize> = (0..count).collect();
    let mut triangles = Vec::with_capacity(count - 2);
    while left.len() > 3 {
        let size = left.len();
        let at = |n: usize| (left[n % size], left[(n + 1) % size], left[(n + 2) % size]);
        // A corner that turns the right way and has nothing in its triangle;
        // failing that one that is flat, failing that any: the face is bent
        // too much or crosses itself, and a triangle is made anyway.
        let ear = |bend: &dyn Fn(f64) -> bool| {
            (0..size).find(|n| {
                let (a, b, c) = at(*n);
                bend(turn(a, b, c)) && !left.iter().any(|p| inside(*p, a, b, c))
            })
        };
        let n = ear(&|t| t > 0.0)
            .or_else(|| ear(&|t| t == 0.0))
            .or_else(|| (0..size).find(|n| turn(at(*n).0, at(*n).1, at(*n).2) >= 0.0))
            .unwrap_or(0);
        let (a, b, c) = at(n);
        triangles.push([a as u32, b as u32, c as u32]);
        left.remove((n + 1) % size);
    }
    triangles.push([left[0] as u32, left[1] as u32, left[2] as u32]);
    Some(triangles)
}

/// A quick check that does not allocate, for the many faces that are fine:
/// every corner turns the same way as the face as a whole does. May say no for
/// a face that is fine, never yes for one that is not.
fn bends_one_way(points: &[[f32; 3]]) -> bool {
    let sub = |a: [f32; 3], b: [f32; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
    let cross = |a: [f32; 3], b: [f32; 3]| {
        [
            a[1] * b[2] - a[2] * b[1],
            a[2] * b[0] - a[0] * b[2],
            a[0] * b[1] - a[1] * b[0],
        ]
    };
    let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let count = points.len();
    let at = |n: usize| points[if n >= count { n - count } else { n }];
    // The direction of the face, measured from its first corner.
    let mut normal = [0.0; 3];
    for n in 1..count - 1 {
        let c = cross(sub(at(n), at(0)), sub(at(n + 1), at(0)));
        normal = [normal[0] + c[0], normal[1] + c[1], normal[2] + c[2]];
    }
    if normal == [0.0; 3] || !normal.iter().all(|v| v.is_finite()) {
        return false;
    }
    (0..count).all(|n| {
        let turn = cross(sub(at(n + 1), at(n)), sub(at(n + 2), at(n + 1)));
        dot(turn, normal) >= 0.0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area(points: &[[f32; 3]], triangle: [u32; 3]) -> f64 {
        let [a, b, c] = triangle.map(|n| points[n as usize]);
        f64::from((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0])) / 2.0
    }

    fn check(points: &[[f32; 3]], expected: f64) {
        let triangles = retriangulate(points).expect("concave");
        assert_eq!(triangles.len(), points.len() - 2);
        let total: f64 = triangles.iter().map(|t| area(points, *t)).sum();
        assert!((total - expected).abs() < 1e-9, "{total} {expected}");
        // The same direction as the face, nowhere flipped.
        assert!(
            triangles.iter().all(|t| area(points, *t) >= 0.0),
            "{triangles:?}"
        );
    }

    #[test]
    fn convex_faces_keep_their_fan() {
        let square = [
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [1.0, 1.0, 0.0],
            [0.0, 1.0, 0.0],
        ];
        assert_eq!(retriangulate(&square), None);
        let flat = [
            [0.0, 0.0, 0.0],
            [1.0, 0.0, 0.0],
            [2.0, 0.0, 0.0],
            [1.0, 1.0, 0.0],
        ];
        assert_eq!(retriangulate(&flat), None);
        assert_eq!(retriangulate(&square[..3]), None);
        let nothing = [[1.0, 1.0, 1.0]; 5];
        assert_eq!(retriangulate(&nothing), None);
    }

    #[test]
    fn concave_faces_are_covered_exactly() {
        // An arrow head: the fan from the first corner would stick out.
        let arrow = [
            [0.0, 0.0, 0.0],
            [4.0, 0.0, 0.0],
            [4.0, 4.0, 0.0],
            [2.0, 1.0, 0.0],
            [0.0, 4.0, 0.0],
        ];
        check(&arrow, 10.0);
        // The same turned the other way round, and standing up.
        let mut reversed = arrow;
        reversed.reverse();
        let triangles = retriangulate(&reversed).unwrap();
        let total: f64 = triangles.iter().map(|t| area(&reversed, *t)).sum();
        assert!((total + 10.0).abs() < 1e-9);
        let standing: Vec<[f32; 3]> = arrow.iter().map(|[x, y, z]| [*z, *x, *y]).collect();
        let triangles = retriangulate(&standing).unwrap();
        assert_eq!(triangles.len(), 3);
        // An L and a comb.
        let l = [
            [0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0],
            [2.0, 1.0, 0.0],
            [1.0, 1.0, 0.0],
            [1.0, 2.0, 0.0],
            [0.0, 2.0, 0.0],
        ];
        check(&l, 3.0);
        let comb = [
            [0.0, 0.0, 0.0],
            [5.0, 0.0, 0.0],
            [5.0, 3.0, 0.0],
            [4.0, 3.0, 0.0],
            [4.0, 1.0, 0.0],
            [3.0, 1.0, 0.0],
            [3.0, 3.0, 0.0],
            [2.0, 3.0, 0.0],
            [2.0, 1.0, 0.0],
            [1.0, 1.0, 0.0],
            [1.0, 3.0, 0.0],
            [0.0, 3.0, 0.0],
        ];
        check(&comb, 11.0);
    }

    #[test]
    fn broken_faces_still_give_the_right_number() {
        // A bow tie and a face with a repeated corner.
        let bow = [
            [0.0, 0.0, 0.0],
            [2.0, 2.0, 0.0],
            [2.0, 0.0, 0.0],
            [0.0, 2.0, 0.0],
        ];
        assert_eq!(retriangulate(&bow).map_or(2, |t| t.len()), 2);
        let twice = [
            [0.0, 0.0, 0.0],
            [2.0, 0.0, 0.0],
            [2.0, 0.0, 0.0],
            [1.0, 1.0, 0.0],
            [1.0, 0.5, 0.0],
        ];
        assert_eq!(retriangulate(&twice).map_or(3, |t| t.len()), 3);
    }
}
