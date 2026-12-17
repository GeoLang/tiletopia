#[cfg(test)]
mod tests {
    use tiletopia_core::bounding_volume::Aabb;
    use tiletopia_core::{BoundingVolume, Refine, Tile, TileContent, Tileset, TilesetAsset};

    #[test]
    fn aabb_expand_and_center() {
        let mut aabb = Aabb::empty();
        aabb.expand_point([0.0, 0.0, 0.0]);
        aabb.expand_point([10.0, 20.0, 30.0]);
        assert_eq!(aabb.center(), [5.0, 10.0, 15.0]);
        assert_eq!(aabb.half_extents(), [5.0, 10.0, 15.0]);
    }

    #[test]
    fn aabb_contains_point() {
        let aabb = Aabb::new([0.0, 0.0, 0.0], [10.0, 10.0, 10.0]);
        assert!(aabb.contains_point([5.0, 5.0, 5.0]));
        assert!(!aabb.contains_point([11.0, 5.0, 5.0]));
    }

    #[test]
    fn aabb_octants_count() {
        let aabb = Aabb::new([0.0, 0.0, 0.0], [10.0, 10.0, 10.0]);
        let octants = aabb.octants();
        assert_eq!(octants.len(), 8);
        // Each octant should be 5×5×5
        for o in &octants {
            let h = o.half_extents();
            assert!((h[0] - 2.5).abs() < 1e-10);
        }
    }

    #[test]
    fn aabb_to_3dtiles_box() {
        let aabb = Aabb::new([0.0, 0.0, 0.0], [10.0, 10.0, 10.0]);
        let b = aabb.to_3dtiles_box();
        assert_eq!(b[0], 5.0); // center x
        assert_eq!(b[3], 5.0); // half-extent x
        assert_eq!(b[7], 5.0); // half-extent y
    }

    #[test]
    fn tileset_json_serialization() {
        let tileset = Tileset {
            asset: TilesetAsset::default(),
            geometric_error: 100.0,
            root: Tile {
                bounding_volume: BoundingVolume::Sphere {
                    sphere: [0.0, 0.0, 0.0, 1000.0],
                },
                geometric_error: 50.0,
                content: Some(TileContent {
                    uri: "tiles/root.pnts".into(),
                }),
                children: vec![],
                refine: Some(Refine::Add),
                transform: None,
            },
        };
        let json = serde_json::to_string(&tileset).unwrap();
        assert!(json.contains("\"geometricError\""));
        assert!(json.contains("\"version\":\"1.1\""));
    }

    #[test]
    fn tileset_json_deserialization() {
        let json = r#"{
            "asset": {"version": "1.1"},
            "geometricError": 100.0,
            "root": {
                "boundingVolume": {"type": "Sphere", "sphere": [0,0,0,1000]},
                "geometricError": 50.0,
                "children": []
            }
        }"#;
        let tileset: Tileset = serde_json::from_str(json).unwrap();
        assert_eq!(tileset.asset.version, "1.1");
        assert_eq!(tileset.geometric_error, 100.0);
    }

    #[test]
    fn spatial_deg_to_rad() {
        use tiletopia_core::spatial::{deg_to_rad, rad_to_deg};
        let rad = deg_to_rad(180.0);
        assert!((rad - std::f64::consts::PI).abs() < 1e-10);
        let deg = rad_to_deg(std::f64::consts::PI);
        assert!((deg - 180.0).abs() < 1e-10);
    }

    #[test]
    fn geodetic_to_ecef_equator() {
        use tiletopia_core::spatial::geodetic_to_ecef;
        let [x, y, z] = geodetic_to_ecef(0.0, 0.0, 0.0);
        // At equator, prime meridian, height 0: x ≈ WGS84_A, y ≈ 0, z ≈ 0
        assert!((x - 6_378_137.0).abs() < 1.0);
        assert!(y.abs() < 1.0);
        assert!(z.abs() < 1.0);
    }
}
