use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody};
use axum::response::Response;
use http_body::{Frame, SizeHint};
use jiff::Timestamp;
use jiff::civil::Date;
use jiff::tz::TimeZone;
use sqlx::Row;
use uuid::Uuid;

use crate::db::Database;
use crate::rfc3339;

const SAVE_INTERVAL: Duration = Duration::from_secs(10);
pub const DAYS_KEPT: i32 = 400;

pub(crate) async fn create_table(pool: &sqlx::SqlitePool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS api_key_usage (
            key_id TEXT NOT NULL,
            day TEXT NOT NULL,
            requests INTEGER NOT NULL,
            bytes INTEGER NOT NULL,
            PRIMARY KEY (key_id, day)
        ) WITHOUT ROWID",
    )
    .execute(pool)
    .await?;
    Ok(())
}

pub fn today() -> Date {
    Timestamp::now().to_zoned_datetime(TimeZone::UTC).date()
}

#[derive(Debug, Clone, Copy)]
struct UnsavedUsage {
    requests: i64,
    bytes: i64,
    last_used_at: Timestamp,
}

type UnsavedByKeyAndDay = HashMap<(Uuid, Date), UnsavedUsage>;

#[derive(Debug, Clone, PartialEq)]
pub struct DayOfUsage {
    pub key_id: Uuid,
    pub day: String,
    pub requests: i64,
    pub bytes: i64,
}

#[derive(Default)]
pub struct KeyUsage {
    unsaved: Mutex<UnsavedByKeyAndDay>,
    saving: tokio::sync::Mutex<()>,
}

impl KeyUsage {
    fn add(&self, key_id: Uuid, day: Date, added: UnsavedUsage) {
        let mut unsaved = self.unsaved.lock().expect("usage lock");
        unsaved
            .entry((key_id, day))
            .and_modify(|usage| {
                usage.requests += added.requests;
                usage.bytes += added.bytes;
                usage.last_used_at = usage.last_used_at.max(added.last_used_at);
            })
            .or_insert(added);
    }

    fn count(&self, key_id: Uuid, requests: i64, bytes: i64) {
        let added = UnsavedUsage {
            requests,
            bytes,
            last_used_at: Timestamp::now(),
        };
        self.add(key_id, today(), added);
    }

    pub async fn save(&self, db: &Database) -> Result<(), sqlx::Error> {
        let _saving = self.saving.lock().await;
        let taken = std::mem::take(&mut *self.unsaved.lock().expect("usage lock"));
        if taken.is_empty() {
            return Ok(());
        }
        let saved = store(db, &taken).await;
        if saved.is_err() {
            for ((key_id, day), usage) in taken {
                self.add(key_id, day, usage);
            }
        }
        saved
    }

    pub fn start(self: Arc<Self>, db: Arc<Database>) {
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(SAVE_INTERVAL).await;
                if let Err(error) = self.save(&db).await {
                    tracing::warn!("saving api key usage failed: {error}");
                }
            }
        });
    }
}

async fn store(db: &Database, usage: &UnsavedByKeyAndDay) -> Result<(), sqlx::Error> {
    // sqlite answers a deferred transaction's first write with SQLITE_BUSY while another connection writes, without waiting
    let mut transaction = db.pool.begin_with("BEGIN IMMEDIATE").await?;
    for ((key_id, day), usage) in usage {
        // requests that end after their key was deleted match no row here
        let known = sqlx::query(
            "UPDATE api_keys SET last_used_at = MAX(COALESCE(last_used_at, ''), ?) WHERE id = ?",
        )
        .bind(rfc3339::format(usage.last_used_at))
        .bind(key_id.to_string())
        .execute(&mut *transaction)
        .await?
        .rows_affected();
        if known == 0 {
            continue;
        }
        sqlx::query(
            "INSERT INTO api_key_usage (key_id, day, requests, bytes) VALUES (?, ?, ?, ?)
             ON CONFLICT(key_id, day) DO UPDATE SET
                 requests = requests + excluded.requests, bytes = bytes + excluded.bytes",
        )
        .bind(key_id.to_string())
        .bind(day.to_string())
        .bind(usage.requests)
        .bind(usage.bytes)
        .execute(&mut *transaction)
        .await?;
    }
    sqlx::query("DELETE FROM api_key_usage WHERE day < ?")
        .bind(first_day_of(DAYS_KEPT).to_string())
        .execute(&mut *transaction)
        .await?;
    transaction.commit().await
}

pub fn first_day_of(days: i32) -> Date {
    today().saturating_sub(jiff::Span::new().days(days - 1))
}

pub async fn usage_since(
    db: &Database,
    key_ids: &[Uuid],
    first_day: Date,
) -> Result<Vec<DayOfUsage>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT key_id, day, requests, bytes FROM api_key_usage
         WHERE key_id IN (SELECT value FROM json_each(?)) AND day >= ? ORDER BY key_id, day",
    )
    .bind(serde_json::json!(key_ids).to_string())
    .bind(first_day.to_string())
    .fetch_all(&db.pool)
    .await?;
    rows.iter()
        .map(|row| {
            let key_id: String = row.get("key_id");
            Ok(DayOfUsage {
                key_id: Uuid::parse_str(&key_id)
                    .map_err(|error| sqlx::Error::Decode(error.into()))?,
                day: row.get("day"),
                requests: row.get("requests"),
                bytes: row.get("bytes"),
            })
        })
        .collect()
}

struct CountedBody {
    body: Body,
    usage: Arc<KeyUsage>,
    key_id: Uuid,
}

impl HttpBody for CountedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
        let this = self.get_mut();
        let frame = ready!(Pin::new(&mut this.body).poll_frame(context));
        if let Some(Ok(frame)) = &frame
            && let Some(data) = frame.data_ref()
        {
            this.usage.count(this.key_id, 0, data.len() as i64);
        }
        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}

pub fn counted(usage: &Arc<KeyUsage>, key_id: Uuid, response: Response) -> Response {
    usage.count(key_id, 1, 0);
    let usage = Arc::clone(usage);
    response.map(|body| {
        Body::new(CountedBody {
            body,
            usage,
            key_id,
        })
    })
}
