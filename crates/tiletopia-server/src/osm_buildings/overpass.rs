use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::http::{StatusCode, header};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use tokio::sync::Semaphore;

use super::elements::{Building, OsmRelation, OsmWay, Tags, WayMember, area_elements, buildings};
use super::{OVERPASS_URL_VAR, TileFailure, unavailable};

// the overpass-api.de usage policy asks clients to rate-limit their calls
const OVERPASS_SLOTS: usize = 2;
const MAX_OVERPASS_BYTES: usize = 32_000_000;
const RETRY_PAUSES: [Duration; 5] = [
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(20),
    Duration::from_secs(30),
];
// browsers open 6 connections to an http/1.1 server, so tiles waiting through a long outage block the page's other requests
const LONGEST_WAITED_OUTAGE: Duration = Duration::from_secs(60);
// overpass answers only what touches the box, and a building inside it can have parts outside it
const PART_MARGIN_DEGREES: f64 = 0.002;

pub(super) struct Overpass {
    url: String,
    client: reqwest::Client,
    slots: Semaphore,
    retry_pauses: &'static [Duration],
    failing_since: Mutex<Option<Instant>>,
}

enum QueryFailure {
    Lasting(TileFailure),
    Passing(TileFailure),
}

fn passing(message: String) -> QueryFailure {
    QueryFailure::Passing(unavailable(message))
}

fn lasting(message: String) -> QueryFailure {
    QueryFailure::Lasting(unavailable(message))
}

impl Overpass {
    pub(super) fn new(url: String) -> Self {
        Overpass {
            url,
            client: reqwest::Client::builder()
                .user_agent(concat!("tiletopia/", env!("CARGO_PKG_VERSION")))
                .timeout(Duration::from_secs(60))
                .build()
                .expect("rustls http client"),
            slots: Semaphore::new(OVERPASS_SLOTS),
            retry_pauses: &RETRY_PAUSES,
            failing_since: Mutex::new(None),
        }
    }

    pub(super) async fn buildings(&self, bounds: [f64; 4]) -> Result<Vec<Building>, TileFailure> {
        // cesium never requests a failed tile again, but it waits for a slow one
        let mut pauses = self.retry_pauses.iter();
        loop {
            let failure = match self.query(bounds).await {
                Ok(buildings) => {
                    *self.failing_since() = None;
                    return Ok(buildings);
                }
                Err(QueryFailure::Lasting(failure)) => return Err(failure),
                Err(QueryFailure::Passing(failure)) => failure,
            };
            let outage = self
                .failing_since()
                .get_or_insert_with(Instant::now)
                .elapsed();
            let Some(pause) = pauses.next().filter(|_| outage < LONGEST_WAITED_OUTAGE) else {
                return Err(failure);
            };
            tracing::warn!("global buildings: {}, trying again in {pause:?}", failure.1);
            tokio::time::sleep(*pause).await;
        }
    }

    fn failing_since(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.failing_since
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    async fn query(&self, bounds: [f64; 4]) -> Result<Vec<Building>, QueryFailure> {
        let _slot = self
            .slots
            .acquire()
            .await
            .expect("the overpass semaphore is never closed");
        let url = &self.url;
        let unread = |error: reqwest::Error| passing(format!("{url} could not be read: {error}"));
        let form = format!(
            "data={}",
            utf8_percent_encode(&query_text(bounds), NON_ALPHANUMERIC)
        );
        let response = self
            .client
            .post(url)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(form)
            .send()
            .await
            .map_err(unread)?;
        let status = response.status();
        if !status.is_success() {
            let message = format!("{url} answered {status}");
            let is_passing = status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS;
            return Err(if is_passing {
                passing(message)
            } else {
                lasting(message)
            });
        }
        let body = response.bytes().await.map_err(unread)?;
        if body.len() > MAX_OVERPASS_BYTES {
            return Err(lasting(format!(
                "{url} answered {} bytes, and the limit is {MAX_OVERPASS_BYTES}",
                body.len()
            )));
        }
        buildings_in_answer(&body)
    }
}

fn query_text([west, south, east, north]: [f64; 4]) -> String {
    let bounds = format!(
        "{},{},{},{}",
        south - PART_MARGIN_DEGREES,
        west - PART_MARGIN_DEGREES,
        north + PART_MARGIN_DEGREES,
        east + PART_MARGIN_DEGREES
    );
    format!(
        "[out:json][timeout:50][bbox:{bounds}];\
         (way[\"building\"];way[\"building:part\"];\
         relation[\"type\"=\"multipolygon\"][\"building\"];\
         relation[\"type\"=\"multipolygon\"][\"building:part\"];);\
         out body;>;out skel qt;"
    )
}

#[derive(Deserialize)]
struct Answer {
    remark: Option<String>,
    elements: Vec<AnswerElement>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum AnswerElement {
    Node {
        id: i64,
        lon: f64,
        lat: f64,
    },
    Way {
        id: i64,
        nodes: Vec<i64>,
        #[serde(default)]
        tags: Tags,
    },
    Relation {
        id: i64,
        members: Vec<AnswerMember>,
        #[serde(default)]
        tags: Tags,
    },
}

#[derive(Deserialize)]
struct AnswerMember {
    #[serde(rename = "type")]
    kind: String,
    #[serde(rename = "ref")]
    id: i64,
    role: String,
}

fn buildings_in_answer(body: &[u8]) -> Result<Vec<Building>, QueryFailure> {
    let answer: Answer = serde_json::from_slice(body).map_err(|error| {
        lasting(format!(
            "{OVERPASS_URL_VAR} did not answer an Overpass element list: {error}"
        ))
    })?;
    // overpass answers 200 with the elements found so far and a remark when a query times out or runs out of memory
    if let Some(remark) = answer.remark {
        return Err(passing(format!(
            "{OVERPASS_URL_VAR} did not finish the query: {remark}"
        )));
    }
    let mut nodes = HashMap::new();
    let mut ways = HashMap::<i64, OsmWay>::new();
    let mut relations = Vec::new();
    for element in answer.elements {
        match element {
            AnswerElement::Node { id, lon, lat } => {
                nodes.insert(id, [lon, lat]);
            }
            AnswerElement::Way {
                id,
                nodes,
                mut tags,
            } => {
                // a building way that is also a relation member comes a second time without its tags
                let way = ways.entry(id).or_default();
                way.nodes = nodes;
                way.tags.append(&mut tags);
            }
            AnswerElement::Relation { id, members, tags } => relations.push(OsmRelation {
                id,
                members: members
                    .into_iter()
                    .filter(|member| member.kind == "way")
                    .map(|member| WayMember {
                        way_id: member.id,
                        is_inner: member.role == "inner",
                    })
                    .collect(),
                tags,
            }),
        }
    }
    let read = area_elements(&ways, &relations, |id| nodes.get(&id).copied());
    if read.missing_references > 0 {
        return Err(lasting(format!(
            "{OVERPASS_URL_VAR} answered {} buildings without all of their nodes and ways",
            read.missing_references
        )));
    }
    Ok(buildings(read.elements))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::{Value, json};

    use super::*;

    fn answer(elements: Value) -> Vec<u8> {
        serde_json::to_vec(&json!({ "elements": elements })).unwrap()
    }

    const SHORT_PAUSES: [Duration; 2] = [Duration::from_millis(1); 2];

    async fn overpass_answering(
        answers: Vec<(StatusCode, Vec<u8>)>,
    ) -> (Overpass, Arc<AtomicUsize>) {
        let asked = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        let app = axum::Router::new().fallback(move || {
            let index = counter.fetch_add(1, Ordering::SeqCst);
            let answer = answers[index.min(answers.len() - 1)].clone();
            async move { answer }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let overpass = Overpass {
            retry_pauses: &SHORT_PAUSES,
            ..Overpass::new(url)
        };
        (overpass, asked)
    }

    fn unfinished() -> Vec<u8> {
        br#"{"elements":[],"remark":"runtime error: Query timed out"}"#.to_vec()
    }

    #[tokio::test]
    async fn a_passing_failure_is_waited_out() {
        let (overpass, asked) = overpass_answering(vec![
            (StatusCode::GATEWAY_TIMEOUT, Vec::new()),
            (StatusCode::OK, unfinished()),
            (StatusCode::OK, answer(json!([]))),
        ])
        .await;
        assert!(overpass.buildings([7.0, 46.0, 7.1, 46.1]).await.is_ok());
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        assert!(overpass.failing_since().is_none());
    }

    #[tokio::test]
    async fn a_long_outage_and_a_refused_query_are_not_waited_out() {
        let bounds = [7.0, 46.0, 7.1, 46.1];
        let (busy, asked) =
            overpass_answering(vec![(StatusCode::TOO_MANY_REQUESTS, Vec::new())]).await;
        let failure = busy.buildings(bounds).await.unwrap_err();
        assert_eq!(failure.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(failure.1.contains("429"), "{}", failure.1);
        assert_eq!(asked.load(Ordering::SeqCst), 3);
        *busy.failing_since() = Some(Instant::now() - LONGEST_WAITED_OUTAGE);
        assert!(busy.buildings(bounds).await.is_err());
        assert_eq!(asked.load(Ordering::SeqCst), 4);

        let (refusing, asked) =
            overpass_answering(vec![(StatusCode::BAD_REQUEST, Vec::new())]).await;
        assert!(refusing.buildings(bounds).await.is_err());
        assert_eq!(asked.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_way_naming_a_node_the_answer_lacks_is_refused() {
        let body = answer(json!([
            { "type": "way", "id": 1, "nodes": [1, 2, 3, 1], "tags": { "building": "yes" } },
        ]));
        assert!(matches!(
            buildings_in_answer(&body),
            Err(QueryFailure::Lasting(_))
        ));
    }

    #[test]
    fn a_building_way_repeated_as_a_relation_member_keeps_its_tags() {
        let node = |id: i64, lon: f64, lat: f64| json!({ "type": "node", "id": id, "lon": lon, "lat": lat });
        let body = answer(json!([
            { "type": "way", "id": 1, "nodes": [1, 2, 3, 1], "tags": { "building": "shed" } },
            { "type": "relation", "id": 5, "tags": { "type": "multipolygon", "building:part": "yes" },
              "members": [{ "type": "way", "ref": 1, "role": "outer" }] },
            { "type": "way", "id": 1, "nodes": [1, 2, 3, 1] },
            node(1, 7.0, 46.0), node(2, 7.001, 46.0), node(3, 7.0, 46.001),
        ]));
        let Ok(read) = buildings_in_answer(&body) else {
            panic!("the answer is whole");
        };
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].outline.tags["building"], "shed");
        assert_eq!(read[0].parts[0].id, 5);
    }
}
