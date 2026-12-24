use super::*;
use crate::mesh_section::{cross, dot};
use std::f64::consts::PI;

const HEADER_700: &str = "700 0 1 0\n@4 test @9 ACIS 7.0  @3 now\n1 1e-06 1e-10\n";

// radius 2 and height 5, with a hole of radius 1 along the axis
pub(crate) const PIPE: &str = "\
body $-1 -1 $-1 $1 $-1 $-1 #
lump $-1 -1 $-1 $-1 $2 $0 #
shell $-1 -1 $-1 $-1 $-1 $3 $-1 $1 #
face $-1 -1 $-1 $4 $7 $2 $-1 $11 forward single #
face $29 -1 $-1 $5 $9 $2 $-1 $12 reversed single #
face $-1 -1 $-1 $6 $15 $2 $-1 $13 forward single #
face $-1 -1 $-1 $-1 $17 $2 $-1 $14 forward single #
loop $-1 -1 $-1 $8 $19 $3 #
loop $-1 -1 $-1 $-1 $20 $3 #
loop $-1 -1 $-1 $10 $21 $4 #
loop $-1 -1 $-1 $-1 $22 $4 #
cone-surface $-1 -1 $-1 0 0 0 0 0 1 2 0 0 1 I I 0 1 2 forward I I I I #
cone-surface $-1 -1 $-1 0 0 0 0 0 1 1 0 0 1 I I 0 1 1 forward I I I I #
plane-surface $-1 -1 $-1 0 0 0 0 0 -1 1 0 0 forward_v I I I I #
plane-surface $-1 -1 $-1 0 0 5 0 0 1 1 0 0 forward_v I I I I #
loop $-1 -1 $-1 $16 $23 $5 #
loop $-1 -1 $-1 $-1 $24 $5 #
loop $-1 -1 $-1 $18 $25 $6 #
loop $-1 -1 $-1 $-1 $26 $6 #
coedge $-1 -1 $-1 $19 $19 $23 $30 forward $7 $-1 #
coedge $-1 -1 $-1 $20 $20 $25 $31 reversed $8 $-1 #
coedge $-1 -1 $-1 $21 $21 $24 $32 reversed $9 $-1 #
coedge $-1 -1 $-1 $22 $22 $26 $33 forward $10 $-1 #
coedge $-1 -1 $-1 $23 $23 $19 $30 reversed $15 $-1 #
coedge $-1 -1 $-1 $24 $24 $21 $32 forward $16 $-1 #
coedge $-1 -1 $-1 $25 $25 $20 $31 forward $17 $-1 #
coedge $-1 -1 $-1 $26 $26 $22 $33 reversed $18 $-1 #
rgb_color-st-attrib $-1 -1 $-1 $-1 $4 1 0 0.2 #
point $-1 -1 $-1 2 0 0 #
color-adesk-attrib $-1 -1 $27 $-1 $4 3 #
edge $-1 -1 $-1 $34 -3.141592653589793 $34 3.141592653589793 $19 $38 forward @7 unknown #
edge $-1 -1 $-1 $35 -3.141592653589793 $35 3.141592653589793 $20 $39 forward @7 unknown #
edge $-1 -1 $-1 $36 -3.141592653589793 $36 3.141592653589793 $21 $40 forward @7 unknown #
edge $-1 -1 $-1 $37 -3.141592653589793 $37 3.141592653589793 $22 $41 forward @7 unknown #
vertex $-1 -1 $-1 $30 $28 #
vertex $-1 -1 $-1 $31 $42 #
vertex $-1 -1 $-1 $32 $43 #
vertex $-1 -1 $-1 $33 $44 #
ellipse-curve $-1 -1 $-1 0 0 0 0 0 1 -2 0 0 1 I I #
ellipse-curve $-1 -1 $-1 0 0 5 0 0 1 -2 0 0 1 I I #
ellipse-curve $-1 -1 $-1 0 0 0 0 0 1 -1 0 0 1 I I #
ellipse-curve $-1 -1 $-1 0 0 5 0 0 1 -1 0 0 1 I I #
point $-1 -1 $-1 2 0 5 #
point $-1 -1 $-1 1 0 0 #
point $-1 -1 $-1 1 0 5 #
";

pub(crate) fn sat(records: &str) -> Vec<u8> {
    format!("{HEADER_700}{records}End-of-ACIS-data\n").into_bytes()
}

fn whole_surface(surface: &str) -> Vec<u8> {
    sat(&format!(
        "body $-1 -1 $-1 $1 $-1 $-1 #\nlump $-1 -1 $-1 $-1 $2 $0 #\n\
         shell $-1 -1 $-1 $-1 $-1 $3 $-1 $1 #\n\
         face $-1 -1 $-1 $-1 $-1 $2 $-1 $4 forward single #\n{surface} #\n"
    ))
}

// a plane, cylinder or spline face inside one loop of straight and curved edges, each given as its start, its curve and its sense
fn one_face(surface: &str, corners: &[&str], curves: &[&str]) -> Vec<u8> {
    let count = corners.len();
    let first = 6;
    let mut records = format!(
        "body $-1 -1 $-1 $1 $-1 $-1 #\nlump $-1 -1 $-1 $-1 $2 $0 #\n\
         shell $-1 -1 $-1 $-1 $-1 $3 $-1 $1 #\n\
         face $-1 -1 $-1 $-1 $4 $2 $-1 $5 forward double out #\n\
         loop $-1 -1 $-1 $-1 $6 $3 #\n{surface} #\n"
    );
    for number in 0..count {
        let next = first + (number + 1) % count;
        let previous = first + (number + count - 1) % count;
        let edge = first + count + number;
        records += &format!("coedge $-1 -1 $-1 ${next} ${previous} $-1 ${edge} forward $4 $-1 #\n");
    }
    for number in 0..count {
        let vertex = |corner: usize| first + 2 * count + corner % count;
        let curve = first + 4 * count + number;
        records += &format!(
            "edge $-1 -1 $-1 ${} 0 ${} 1 $6 ${curve} forward @7 unknown #\n",
            vertex(number),
            vertex(number + 1)
        );
    }
    for number in 0..count {
        let point = first + 3 * count + number;
        records += &format!("vertex $-1 -1 $-1 $6 ${point} #\n");
    }
    for corner in corners {
        records += &format!("point $-1 -1 $-1 {corner} #\n");
    }
    for curve in curves {
        records += &format!("{curve} #\n");
    }
    sat(&records)
}

// the same records as autocad 2013 and later write them
pub(crate) fn as_sab(sat: &[u8]) -> Vec<u8> {
    let records = std::str::from_utf8(&sat[HEADER_700.len()..]).unwrap();
    let mut sab = b"ACIS BinaryFile".to_vec();
    for number in [700_i32, 0, 1, 0] {
        sab.extend(number.to_le_bytes());
    }
    for text in ["test", "ACIS 7.0", "now"] {
        sab.extend([7, text.len() as u8]);
        sab.extend(text.as_bytes());
    }
    for number in [1.0_f64, 1e-6, 1e-10] {
        sab.push(6);
        sab.extend(number.to_le_bytes());
    }
    let identifier = |sab: &mut Vec<u8>, name: &str| {
        let parts: Vec<&str> = name.split('-').collect();
        for (number, part) in parts.iter().enumerate() {
            sab.extend([
                if number + 1 == parts.len() { 13 } else { 14 },
                part.len() as u8,
            ]);
            sab.extend(part.as_bytes());
        }
    };
    for record in records.split('#') {
        let mut words = record.split_ascii_whitespace();
        identifier(&mut sab, words.next().unwrap());
        while let Some(word) = words.next() {
            if let Some(reference) = word.strip_prefix('$') {
                sab.push(12);
                sab.extend(reference.parse::<i32>().unwrap().to_le_bytes());
            } else if let Ok(number) = word.parse::<f64>() {
                sab.push(6);
                sab.extend(number.to_le_bytes());
            } else if word.starts_with('@') {
                let text = words.next().unwrap();
                sab.extend([7, text.len() as u8]);
                sab.extend(text.as_bytes());
            } else {
                sab.push(if word == "reversed" { 10 } else { 11 });
            }
        }
        if !record.trim_start().starts_with("End") {
            sab.push(17);
        }
    }
    sab
}

fn tessellated(data: &[u8]) -> AcisMesh {
    let mesh = tessellate(data, &VertexBudget::new(1_000_000)).unwrap();
    assert_eq!(mesh.missing_faces, Vec::<String>::new());
    mesh
}

#[derive(Debug)]
struct Measure {
    volume: f64,
    area: f64,
    open_edges: usize,
}

fn measure(faces: &[AcisFace]) -> Measure {
    let mut measure = Measure {
        volume: 0.0,
        area: 0.0,
        open_edges: 0,
    };
    let mut uses: HashMap<[[u64; 3]; 2], i64> = HashMap::new();
    for face in faces {
        for triangle in &face.triangles {
            let [first, second, third] = triangle.map(|corner| face.positions[corner as usize]);
            let normal = cross(sub(second, first), sub(third, first));
            measure.area += dot(normal, normal).sqrt() / 2.0;
            measure.volume += dot(first, cross(second, third)) / 6.0;
            for corner in triangle {
                assert!(dot(normal, face.normals[*corner as usize]) > 0.0);
            }
            let bits = [first, second, third].map(|at| at.map(|value| (value + 0.0).to_bits()));
            for (from, to) in [(0, 1), (1, 2), (2, 0)] {
                *uses.entry([bits[from], bits[to]]).or_default() += 1;
                *uses.entry([bits[to], bits[from]]).or_default() -= 1;
            }
        }
    }
    measure.open_edges = uses.values().filter(|uses| **uses > 0).count();
    measure
}

fn assert_near(actual: f64, exact: f64) {
    // the most that chords of 15 degrees take from a circle is 1.2 percent
    assert!(
        (actual / exact - 1.0).abs() < 0.012,
        "{actual} is not {exact}"
    );
}

fn assert_encloses(data: &[u8], volume: f64, area: f64) {
    let measure = measure(&tessellated(data).faces);
    assert_eq!(measure.open_edges, 0, "{measure:?}");
    assert_near(measure.volume, volume);
    assert_near(measure.area, area);
}

#[test]
fn a_pipe_is_closed_and_has_its_volume_as_text_as_cipher_and_as_binary() {
    let text = sat(PIPE);
    for data in [text.clone(), decipher(&text), as_sab(&text)] {
        assert_encloses(&data, 15.0 * PI, 36.0 * PI);
    }
}

#[test]
fn whole_spheres_and_tori_have_no_edges_and_are_closed() {
    let sphere = |radius: &str| {
        whole_surface(&format!(
            "sphere-surface $-1 -1 $-1 7 8 9 {radius} 1 0 0 0 0 1 forward_v I I I I"
        ))
    };
    assert_encloses(&sphere("3"), 36.0 * PI, 36.0 * PI);
    // a negative radius turns the outside in
    assert_encloses(&sphere("-3"), -36.0 * PI, 36.0 * PI);
    let torus = whole_surface("torus-surface $-1 -1 $-1 1 2 3 0 0 1 5 2 1 0 0 forward_v I I I I");
    assert_encloses(&torus, 40.0 * PI * PI, 40.0 * PI * PI);
}

#[test]
fn faces_of_a_sphere_keep_to_the_left_of_their_loop() {
    let sphere = "sphere-surface $-1 -1 $-1 0 0 0 5 1 0 0 0 0 1 forward_v I I I I";
    let corners = ["4 0 3"];
    // a circle at a height of 3 bounds a cap of height 2 or the rest of the sphere
    let cap = one_face(
        sphere,
        &corners,
        &["ellipse-curve $-1 -1 $-1 0 0 3 0 0 1 4 0 0 1 I I"],
    );
    let rest = one_face(
        sphere,
        &corners,
        &["ellipse-curve $-1 -1 $-1 0 0 3 0 0 -1 4 0 0 1 I I"],
    );
    assert_near(measure(&tessellated(&cap).faces).area, 20.0 * PI);
    assert_near(measure(&tessellated(&rest).faces).area, 80.0 * PI);
}

#[test]
fn a_cone_face_with_one_circle_ends_at_its_tip() {
    let cone = "cone-surface $-1 -1 $-1 0 0 0 0 0 1 3 0 0 1 I I -0.6 0.8 3 forward I I I I";
    let face = one_face(
        cone,
        &["3 0 0"],
        &["ellipse-curve $-1 -1 $-1 0 0 0 0 0 1 3 0 0 1 I I"],
    );
    let mesh = tessellated(&face);
    assert_near(measure(&mesh.faces).area, 15.0 * PI);
    let highest = mesh.faces[0].positions.iter().map(|position| position[2]);
    assert!((highest.fold(0.0, f64::max) - 4.0).abs() < 1e-9);
}

const BENT_EDGES: [&str; 4] = [
    "straight-curve $-1 -1 $-1 1 0 0 0 0 1 I I",
    "intcurve-curve $-1 -1 $-1 forward { exactcur full nurbs 2 open 2 0 2 1 2 \
     1 0 4 1 1 1 4 0.7071067811865476 0 1 4 1 0 } I I",
    "straight-curve $-1 -1 $-1 0 1 0 0 0 1 I I",
    "intcurve-curve $-1 -1 $-1 reversed { ref 0 } I I",
];

#[test]
fn stored_splines_and_swept_and_turned_curves_are_the_same_quarter_of_a_cylinder() {
    let bottom =
        "{ exactcur full nurbs 2 open 2 0 2 1 2 1 0 0 1 1 1 0 0.7071067811865476 0 1 0 1 0 }";
    let stored = "exactsur full nurbs 2 1 u open open none none 2 2 0 2 1 2 0 1 1 1 \
         1 0 0 1 1 1 0 0.7071067811865476 0 1 0 1 1 0 4 1 1 1 4 0.7071067811865476 0 1 4 1 0";
    let swept = format!(
        "sumsur intcurve forward {bottom} F 0 F 1 straight 0 0 0 0 0 1 I I 0 0 0 none F 0 F 1 F 0 F 4"
    );
    let turned =
        "rotsur straight 1 0 0 0 0 1 I I 0 0 0 0 0 -1 none F 0 F 4 F -1.5707963267948966 F 0";
    let bottom_edge = format!("intcurve-curve $-1 -1 $-1 forward {bottom} I I");
    let top_edge = "ellipse-curve $-1 -1 $-1 0 0 4 0 0 -1 1 0 0 1 I I";
    for surface in [stored, &swept, turned] {
        let face = one_face(
            &format!("spline-surface $-1 -1 $-1 forward {{ {surface} }} I I I I"),
            &["1 0 0", "0 1 0", "0 1 4", "1 0 4"],
            &[&bottom_edge, BENT_EDGES[2], top_edge, BENT_EDGES[0]],
        );
        let mesh = tessellated(&face);
        assert_near(measure(&mesh.faces).area, 2.0 * PI);
        for (position, normal) in mesh.faces[0].positions.iter().zip(&mesh.faces[0].normals) {
            assert!((position[0].hypot(position[1]) - 1.0).abs() < 1e-9);
            assert!(
                (normal[0] - position[0]).abs() < 1e-6,
                "{normal:?} {position:?}"
            );
        }
    }
}

#[test]
fn face_colors_come_from_the_attributes_and_a_true_color_wins() {
    let colors: Vec<_> = tessellated(&sat(PIPE))
        .faces
        .iter()
        .map(|face| face.color)
        .collect();
    assert_eq!(
        colors,
        [None, Some(FaceColor::Rgb([255, 0, 51])), None, None]
    );
}

#[test]
fn a_face_on_an_unread_surface_is_named_and_the_others_are_drawn() {
    let pipe = PIPE.replacen(
        "cone-surface $-1 -1 $-1 0 0 0 0 0 1 1 0 0 1 I I 0 1 1 forward",
        "spline-surface $-1 -1 $-1 forward { sweepsur none }",
        1,
    );
    let mesh = tessellate(&sat(&pipe), &VertexBudget::new(1_000_000)).unwrap();
    assert_eq!(mesh.faces.len(), 3);
    assert_eq!(
        mesh.missing_faces,
        ["face 4: a sweepsur surface stored without a spline"]
    );
}

#[test]
fn a_solid_past_the_vertex_budget_is_refused() {
    let refused = tessellate(&sat(PIPE), &VertexBudget::new(60));
    assert!(
        matches!(refused, Err(AcisError::TooLarge(60))),
        "{refused:?}"
    );
}

#[test]
fn damaged_data_ends_in_an_error_or_missing_faces() {
    let text = sat(PIPE);
    let binary = as_sab(&text);
    for data in [text, binary] {
        for cut in (0..data.len()).step_by(97) {
            let _ = tessellate(&data[..cut], &VertexBudget::new(100_000));
        }
        for position in (0..data.len()).step_by(53) {
            for replacement in [b'9', b'-', 0xff] {
                let mut damaged = data.clone();
                damaged[position] = replacement;
                let _ = tessellate(&damaged, &VertexBudget::new(100_000));
            }
        }
    }
    let looped = PIPE.replacen("face $-1 -1 $-1 $-1 $17", "face $-1 -1 $-1 $3 $17", 1);
    let refused = tessellate(&sat(&looped), &VertexBudget::new(100_000));
    assert!(
        matches!(refused, Err(AcisError::Malformed(_))),
        "{refused:?}"
    );
}

#[test]
fn faces_that_name_the_same_loop_are_drawn_once() {
    let shared = PIPE.replacen("$-1 $17 $2", "$-1 $15 $2", 1);
    let mesh = tessellate(&sat(&shared), &VertexBudget::new(100_000)).unwrap();
    assert_eq!(mesh.faces.len(), 3);
    assert_eq!(
        mesh.missing_faces,
        ["face 6: damaged ACIS data: record 15 is used twice"]
    );
}

#[test]
fn a_loop_that_repeats_an_edge_stops_at_the_vertex_limit() {
    const REPEATS: usize = 20_000;
    let first = PIPE.lines().count();
    let mut records = PIPE.replacen("$8 $19 $3 #", &format!("$8 ${first} $3 #"), 1);
    for number in 0..REPEATS {
        let next = first + (number + 1) % REPEATS;
        records += &format!("coedge $-1 -1 $-1 ${next} $-1 $-1 $30 forward $7 $-1 #\n");
    }
    let mesh = tessellate(&sat(&records), &VertexBudget::new(1_000_000)).unwrap();
    assert_eq!(
        mesh.missing_faces,
        ["face 3: it needs more than 100000 vertices"]
    );
}

#[test]
fn records_read_again_and_again_end_in_an_error() {
    let data = sat(PIPE);
    let records = Records::read(&data, 100_000).unwrap();
    let refused = (0..1_000_000).find_map(|_| records.tokens(0).err());
    assert!(
        matches!(refused, Some(AcisError::Unsupported(_))),
        "{refused:?}"
    );
}
