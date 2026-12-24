use std::path::{Path, PathBuf};

use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};
use quick_xml::{Reader, Writer};

use crate::asset_failure::AssetFailure;
use crate::base_terrain::TerrainSurface;
use crate::upload::lowercase_extension;

fn xml_failure(error: impl std::fmt::Display) -> AssetFailure {
    AssetFailure::UploadedData(format!("the KML could not be read: {error}"))
}

#[derive(Debug, Default)]
struct ModelPlace {
    altitude_mode: String,
    longitude: String,
    latitude: String,
    altitude: String,
}

impl ModelPlace {
    fn field(&mut self, name: &[u8]) -> Option<&mut String> {
        match name {
            b"altitudeMode" => Some(&mut self.altitude_mode),
            b"longitude" => Some(&mut self.longitude),
            b"latitude" => Some(&mut self.latitude),
            b"altitude" => Some(&mut self.altitude),
            _ => None,
        }
    }

    fn number(name: &str, text: &str) -> Result<f64, AssetFailure> {
        text.trim()
            .parse()
            .ok()
            .filter(|value: &f64| value.is_finite())
            .ok_or_else(|| {
                AssetFailure::UploadedData(format!("a KML model has the {name} {text:?}"))
            })
    }

    fn point(&self) -> Result<[f64; 2], AssetFailure> {
        Ok([
            Self::number("longitude", &self.longitude)?,
            Self::number("latitude", &self.latitude)?,
        ])
    }

    fn altitude_above(&self, ground: f64) -> Result<f64, AssetFailure> {
        // kml makes clampToGround the mode of a model that names none
        match self.altitude_mode.trim() {
            "" | "clampToGround" => Ok(ground),
            "relativeToGround" if self.altitude.trim().is_empty() => Ok(ground),
            "relativeToGround" => Ok(ground + Self::number("altitude", &self.altitude)?),
            "absolute" => Self::number("altitude", &self.altitude),
            other => Err(AssetFailure::UploadedData(format!(
                "a KML model has the altitudeMode {other}: clampToGround, relativeToGround and absolute are placed on a base terrain"
            ))),
        }
    }
}

fn model_places(kml: &str) -> Result<Vec<ModelPlace>, AssetFailure> {
    let mut reader = Reader::from_str(kml);
    let mut places = Vec::new();
    let mut open_model: Option<ModelPlace> = None;
    let mut text = String::new();
    loop {
        match reader.read_event().map_err(xml_failure)? {
            Event::Start(element) => {
                text.clear();
                if element.local_name().as_ref() == b"Model" {
                    open_model = Some(ModelPlace::default());
                }
            }
            Event::Text(part) => text.push_str(&part.decode().map_err(xml_failure)?),
            Event::End(element) => {
                let name = element.local_name();
                if name.as_ref() == b"Model" {
                    places.extend(open_model.take());
                } else if let Some(field) = open_model
                    .as_mut()
                    .and_then(|model| model.field(name.as_ref()))
                {
                    field.clone_from(&text);
                }
            }
            Event::Eof => return Ok(places),
            _ => {}
        }
    }
}

fn write_element(
    writer: &mut Writer<Vec<u8>>,
    prefix: &str,
    name: &str,
    text: &str,
) -> std::io::Result<()> {
    let name = format!("{prefix}{name}");
    writer.write_event(Event::Start(BytesStart::new(name.as_str())))?;
    writer.write_event(Event::Text(BytesText::new(text)))?;
    writer.write_event(Event::End(BytesEnd::new(name.as_str())))
}

fn with_model_altitudes(kml: &str, altitudes: &[f64]) -> Result<Vec<u8>, AssetFailure> {
    let mut reader = Reader::from_str(kml);
    let mut writer = Writer::new(Vec::new());
    let mut altitudes = altitudes.iter();
    let mut altitude_of_model = None;
    let mut is_dropping = false;
    loop {
        let event = reader.read_event().map_err(xml_failure)?;
        let replaced = |name: &[u8]| matches!(name, b"altitudeMode" | b"altitude");
        match &event {
            Event::Eof => return Ok(writer.into_inner()),
            Event::Start(element) if element.local_name().as_ref() == b"Model" => {
                altitude_of_model = altitudes.next();
            }
            Event::End(element) if element.local_name().as_ref() == b"Model" => {
                altitude_of_model = None;
            }
            Event::Start(element)
                if altitude_of_model.is_some() && replaced(element.local_name().as_ref()) =>
            {
                is_dropping = true;
            }
            Event::End(element) if is_dropping && replaced(element.local_name().as_ref()) => {
                is_dropping = false;
                continue;
            }
            Event::Empty(element)
                if altitude_of_model.is_some() && replaced(element.local_name().as_ref()) =>
            {
                continue;
            }
            _ => {}
        }
        if is_dropping {
            continue;
        }
        let prefix_of = |name: &[u8]| {
            let name = String::from_utf8_lossy(name);
            name.split_once(':')
                .map(|(prefix, _)| format!("{prefix}:"))
                .unwrap_or_default()
        };
        match (&event, altitude_of_model) {
            (Event::Start(element), Some(_)) if element.local_name().as_ref() == b"Location" => {
                let prefix = prefix_of(element.name().as_ref());
                write_element(&mut writer, &prefix, "altitudeMode", "absolute")?;
            }
            (Event::End(element), Some(altitude))
                if element.local_name().as_ref() == b"Location" =>
            {
                let prefix = prefix_of(element.name().as_ref());
                write_element(&mut writer, &prefix, "altitude", &altitude.to_string())?;
            }
            _ => {}
        }
        writer.write_event(event)?;
    }
}

fn link_folder(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let path = entry?.path();
        let target = to.join(path.file_name().unwrap_or_default());
        if path.is_dir() {
            link_folder(&path, &target)?;
        } else if lowercase_extension(&path) != "kml" {
            std::fs::hard_link(&path, &target)?;
        }
    }
    Ok(())
}

pub(crate) fn kml_on_terrain(
    kml: &Path,
    base: &TerrainSurface,
    folder: &Path,
) -> Result<PathBuf, AssetFailure> {
    let text = std::fs::read_to_string(kml)?;
    let places = model_places(&text)?;
    if places.is_empty() {
        return Ok(kml.to_path_buf());
    }
    let points = places
        .iter()
        .map(ModelPlace::point)
        .collect::<Result<Vec<_>, _>>()?;
    let mut altitudes = Vec::with_capacity(places.len());
    for (place, point) in places.iter().zip(points) {
        let ground = base.finest_heights(&[point])?[0];
        altitudes.push(place.altitude_above(ground)?);
    }
    // mago tiles every kml of the folder it reads the models from
    link_folder(kml.parent().unwrap_or(kml), folder)?;
    let placed = folder.join(kml.file_name().unwrap_or_default());
    std::fs::write(&placed, with_model_altitudes(&text, &altitudes)?)?;
    Ok(placed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KML: &str = r#"<kml xmlns="http://www.opengis.net/kml/2.2"><Document>
<Placemark><LookAt><altitude>5</altitude></LookAt><Model><altitudeMode>relativeToGround</altitudeMode>
<Location><longitude>7.5</longitude><latitude>46.5</latitude><altitude>2.5</altitude></Location>
<Scale><x>1</x></Scale></Model></Placemark>
<Placemark><Model><Location><longitude>8</longitude><latitude>47</latitude></Location></Model></Placemark>
<Placemark><Model><altitudeMode>absolute</altitudeMode><Location><longitude>9</longitude>
<latitude>48</latitude><altitude>900</altitude></Location></Model></Placemark>
</Document></kml>"#;

    #[test]
    fn models_get_absolute_altitudes_and_the_rest_of_the_kml_stays() {
        let places = model_places(KML).unwrap();
        let points: Vec<[f64; 2]> = places.iter().map(|place| place.point().unwrap()).collect();
        assert_eq!(points, [[7.5, 46.5], [8.0, 47.0], [9.0, 48.0]]);
        let altitudes: Vec<f64> = places
            .iter()
            .map(|place| place.altitude_above(100.0).unwrap())
            .collect();
        assert_eq!(altitudes, [102.5, 100.0, 900.0]);

        let written = String::from_utf8(with_model_altitudes(KML, &altitudes).unwrap()).unwrap();

        let placed = model_places(&written).unwrap();
        assert!(placed.iter().all(|place| place.altitude_mode == "absolute"));
        let found: Vec<&str> = placed.iter().map(|place| place.altitude.as_str()).collect();
        assert_eq!(found, ["102.5", "100", "900"]);
        assert_eq!(written.matches("<altitudeMode>").count(), 3);
        assert!(written.contains("<LookAt><altitude>5</altitude></LookAt>"));
        assert!(written.contains("<Scale><x>1</x></Scale>"));
    }

    #[test]
    fn a_model_with_no_place_or_an_undersea_mode_is_refused() {
        let unplaced = ModelPlace::default();
        assert!(unplaced.point().is_err());
        let undersea = ModelPlace {
            altitude_mode: "clampToSeaFloor".to_string(),
            ..ModelPlace::default()
        };
        let error = undersea.altitude_above(0.0).unwrap_err().to_string();
        assert!(error.contains("clampToSeaFloor"), "{error}");
    }
}
