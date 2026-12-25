use serde::{Deserialize, Serialize};

/// Validate a tileset.json file.
pub fn validate_tileset(tileset_json: &str) -> Vec<ValidationError> {
    let mut errors = Vec::new();

    // Parse JSON
    let parsed: Result<serde_json::Value, _> = serde_json::from_str(tileset_json);
    let value = match parsed {
        Ok(v) => v,
        Err(e) => {
            errors.push(ValidationError {
                check: "TilesetSchema".to_string(),
                message: format!("Invalid JSON: {}", e),
                severity: ErrorSeverity::Error,
            });
            return errors;
        }
    };

    // Check required fields
    if value.get("asset").is_none() {
        errors.push(ValidationError {
            check: "TilesetSchema".to_string(),
            message: "Missing required field: asset".to_string(),
            severity: ErrorSeverity::Error,
        });
    }
    if value.get("geometricError").is_none() {
        errors.push(ValidationError {
            check: "TilesetSchema".to_string(),
            message: "Missing required field: geometricError".to_string(),
            severity: ErrorSeverity::Error,
        });
    }
    if value.get("root").is_none() {
        errors.push(ValidationError {
            check: "TilesetSchema".to_string(),
            message: "Missing required field: root".to_string(),
            severity: ErrorSeverity::Error,
        });
    }

    // Check asset version
    if let Some(asset) = value.get("asset") {
        if let Some(version) = asset.get("version") {
            let v = version.as_str().unwrap_or("");
            if v != "1.0" && v != "1.1" {
                errors.push(ValidationError {
                    check: "TilesetSchema".to_string(),
                    message: format!("Unexpected asset version: {}", v),
                    severity: ErrorSeverity::Warning,
                });
            }
        } else {
            errors.push(ValidationError {
                check: "TilesetSchema".to_string(),
                message: "Missing asset.version".to_string(),
                severity: ErrorSeverity::Error,
            });
        }
    }

    // Check root has boundingVolume
    if let Some(root) = value.get("root") {
        if root.get("boundingVolume").is_none() {
            errors.push(ValidationError {
                check: "BoundingVolumes".to_string(),
                message: "Root tile missing boundingVolume".to_string(),
                severity: ErrorSeverity::Error,
            });
        }
        if root.get("geometricError").is_none() {
            errors.push(ValidationError {
                check: "GeometricErrorHierarchy".to_string(),
                message: "Root tile missing geometricError".to_string(),
                severity: ErrorSeverity::Error,
            });
        }
    }

    errors
}

/// A validation error.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidationError {
    pub check: String,
    pub message: String,
    pub severity: ErrorSeverity,
}

/// Error severity.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum ErrorSeverity {
    Error,
    Warning,
    Info,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_valid_tileset() {
        let tileset = r#"{
            "asset": { "version": "1.1" },
            "geometricError": 100.0,
            "root": {
                "boundingVolume": { "region": [0, 0, 1, 1, 0, 100] },
                "geometricError": 50.0,
                "refine": "ADD"
            }
        }"#;
        let errors = validate_tileset(tileset);
        assert_eq!(errors.len(), 0);
    }

    #[test]
    fn test_validate_missing_fields() {
        let tileset = r#"{ "asset": { "version": "1.1" } }"#;
        let errors = validate_tileset(tileset);
        assert!(errors.len() >= 2); // missing geometricError and root
    }

    #[test]
    fn test_validate_invalid_json() {
        let errors = validate_tileset("not json at all");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].message.contains("Invalid JSON"));
    }
}
