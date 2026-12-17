use crate::tile_cache::setting_text;

pub const URL_VAR: &str = "TILETOPIA_WORLD_IMAGERY_URL";
pub const ATTRIBUTION_VAR: &str = "TILETOPIA_WORLD_IMAGERY_ATTRIBUTION";
pub const MAX_ZOOM_VAR: &str = "TILETOPIA_WORLD_IMAGERY_MAX_ZOOM";

// createWorldImageryAsync asks for one of these, for its aerial, labelled and road styles
pub const ION_ASSET_IDS: [i64; 3] = [2, 3, 4];

#[derive(Debug)]
pub struct WorldImagery {
    pub url_template: String,
    pub attribution: String,
    pub max_zoom: u32,
}

impl WorldImagery {
    pub fn from_env() -> Result<Option<Self>, String> {
        Self::from_settings(
            setting_text(URL_VAR),
            setting_text(ATTRIBUTION_VAR),
            setting_text(MAX_ZOOM_VAR),
        )
    }

    fn from_settings(
        url_template: Option<String>,
        attribution: Option<String>,
        max_zoom: Option<String>,
    ) -> Result<Option<Self>, String> {
        let (url_template, attribution, max_zoom) = match (url_template, attribution, max_zoom) {
            (None, None, None) => return Ok(None),
            (Some(url_template), Some(attribution), Some(max_zoom)) => {
                (url_template, attribution, max_zoom)
            }
            _ => {
                return Err(format!(
                    "set {URL_VAR}, {ATTRIBUTION_VAR} and {MAX_ZOOM_VAR} together, or none of them"
                ));
            }
        };
        let is_web_url =
            url_template.starts_with("https://") || url_template.starts_with("http://");
        let has_row = url_template.contains("{y}") || url_template.contains("{reverseY}");
        if !is_web_url || !has_row || !url_template.contains("{z}") || !url_template.contains("{x}")
        {
            return Err(format!(
                "{URL_VAR} is {url_template:?}, expected a tile URL such as https://tile.example.com/{{z}}/{{x}}/{{y}}.png"
            ));
        }
        let max_zoom = max_zoom
            .parse()
            .map_err(|_| format!("{MAX_ZOOM_VAR} is {max_zoom:?}, expected a whole number"))?;
        Ok(Some(WorldImagery {
            url_template,
            attribution,
            max_zoom,
        }))
    }

    pub(crate) fn is_named_by_ion_id(&self, ion_id: &str) -> bool {
        ion_id
            .parse()
            .is_ok_and(|ion_id| ION_ASSET_IDS.contains(&ion_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(values: [&str; 3]) -> Result<Option<WorldImagery>, String> {
        let [url_template, attribution, max_zoom] =
            values.map(|value| (!value.is_empty()).then(|| value.to_string()));
        WorldImagery::from_settings(url_template, attribution, max_zoom)
    }

    #[test]
    fn world_imagery_is_off_with_nothing_set_and_refused_with_part_of_it() {
        assert!(settings(["", "", ""]).unwrap().is_none());
        let tiles = "https://tile.example.com/{z}/{x}/{y}.png";
        assert!(settings([tiles, "© Example", "19"]).unwrap().is_some());
        for (values, named) in [
            ([tiles, "", "19"], ATTRIBUTION_VAR),
            ([tiles, "© Example", ""], MAX_ZOOM_VAR),
            (["", "© Example", "19"], URL_VAR),
            ([tiles, "© Example", "deep"], MAX_ZOOM_VAR),
            (["https://tile.example.com/", "© Example", "19"], URL_VAR),
            (
                ["tile.example.com/{z}/{x}/{y}.png", "© Example", "19"],
                URL_VAR,
            ),
        ] {
            let refusal = settings(values).unwrap_err();
            assert!(refusal.contains(named), "{refusal}");
        }
    }
}
