use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

/// Kinds Claude writes after the meeting; regenerating replaces them, never the assistant's answers.
pub const NOTE_KINDS: [&str; 3] = ["decision", "action", "term"];
pub const ANSWER_KIND: &str = "answer";

/// Something noted about a meeting: a decision, action item or term, or a live assistant answer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, sqlx::FromRow)]
pub struct Insight {
    pub id: String,
    pub meeting_id: String,
    pub kind: String,
    pub text: String,
    pub owner: Option<String>,
    /// Seconds from the start of the recording it refers to.
    pub audio_time: Option<f64>,
    /// Where an answer came from, e.g. "Web" or "Obsidian · Procesos.md".
    pub source: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewInsight {
    pub kind: String,
    pub text: String,
    pub owner: Option<String>,
    pub audio_time: Option<f64>,
    pub source: Option<String>,
}

pub struct InsightsRepository;

impl InsightsRepository {
    pub async fn list(pool: &SqlitePool, meeting_id: &str) -> Result<Vec<Insight>, sqlx::Error> {
        sqlx::query_as(
            "SELECT id, meeting_id, kind, text, owner, audio_time, source, created_at FROM meeting_insights
             WHERE meeting_id = ? ORDER BY audio_time IS NULL, audio_time, created_at",
        )
        .bind(meeting_id)
        .fetch_all(pool)
        .await
    }

    pub async fn add(pool: &SqlitePool, meeting_id: &str, insight: &NewInsight) -> Result<(), sqlx::Error> {
        insert(pool, meeting_id, insight).await
    }

    /// Replaces the notes written after the meeting, keeping the assistant's answers.
    pub async fn replace_notes(pool: &SqlitePool, meeting_id: &str, notes: &[NewInsight]) -> Result<(), sqlx::Error> {
        let mut tx = pool.begin().await?;
        sqlx::query("DELETE FROM meeting_insights WHERE meeting_id = ? AND kind IN (?, ?, ?)")
            .bind(meeting_id)
            .bind(NOTE_KINDS[0])
            .bind(NOTE_KINDS[1])
            .bind(NOTE_KINDS[2])
            .execute(&mut *tx)
            .await?;
        for note in notes {
            insert(&mut *tx, meeting_id, note).await?;
        }
        tx.commit().await
    }

    pub async fn update_text(pool: &SqlitePool, id: &str, text: &str) -> Result<bool, sqlx::Error> {
        let result = sqlx::query("UPDATE meeting_insights SET text = ? WHERE id = ?")
            .bind(text.trim())
            .bind(id)
            .execute(pool)
            .await?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn delete(pool: &SqlitePool, id: &str) -> Result<bool, sqlx::Error> {
        let result = sqlx::query("DELETE FROM meeting_insights WHERE id = ?").bind(id).execute(pool).await?;
        Ok(result.rows_affected() > 0)
    }
}

async fn insert<'e, E>(executor: E, meeting_id: &str, insight: &NewInsight) -> Result<(), sqlx::Error>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query(
        "INSERT INTO meeting_insights (id, meeting_id, kind, text, owner, audio_time, source, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(format!("insight-{}", uuid::Uuid::new_v4()))
    .bind(meeting_id)
    .bind(&insight.kind)
    .bind(insight.text.trim())
    .bind(&insight.owner)
    .bind(insight.audio_time)
    .bind(&insight.source)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(executor)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn pool() -> SqlitePool {
        let pool = SqlitePool::connect("sqlite::memory:").await.unwrap();
        sqlx::query("CREATE TABLE meetings (id TEXT PRIMARY KEY)").execute(&pool).await.unwrap();
        sqlx::query(include_str!("../../../migrations/20261204000000_add_meeting_insights.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO meetings (id) VALUES ('m1')").execute(&pool).await.unwrap();
        pool
    }

    fn new(kind: &str, text: &str, at: Option<f64>) -> NewInsight {
        NewInsight { kind: kind.into(), text: text.into(), owner: None, audio_time: at, source: None }
    }

    #[tokio::test]
    async fn regenerating_notes_keeps_the_assistant_answers() {
        let pool = pool().await;
        InsightsRepository::add(&pool, "m1", &new(ANSWER_KIND, "27 °C", Some(30.0))).await.unwrap();
        InsightsRepository::replace_notes(&pool, "m1", &[new("decision", "Release el jueves", Some(10.0))]).await.unwrap();
        InsightsRepository::replace_notes(&pool, "m1", &[new("action", "Revisar el ticket", Some(20.0))]).await.unwrap();

        let kinds: Vec<String> = InsightsRepository::list(&pool, "m1").await.unwrap().into_iter().map(|i| i.kind).collect();
        assert_eq!(kinds, ["action", "answer"]);
    }

    #[tokio::test]
    async fn insights_come_in_the_order_they_were_said_and_can_be_edited() {
        let pool = pool().await;
        InsightsRepository::replace_notes(
            &pool,
            "m1",
            &[new("term", "sin minuto", None), new("decision", "segundo", Some(90.0)), new("action", "primero", Some(5.0))],
        )
        .await
        .unwrap();
        let listed = InsightsRepository::list(&pool, "m1").await.unwrap();
        let texts: Vec<&str> = listed.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(texts, ["primero", "segundo", "sin minuto"]);

        assert!(InsightsRepository::update_text(&pool, &listed[0].id, " corregido ").await.unwrap());
        assert!(InsightsRepository::delete(&pool, &listed[1].id).await.unwrap());
        let texts: Vec<String> = InsightsRepository::list(&pool, "m1").await.unwrap().into_iter().map(|i| i.text).collect();
        assert_eq!(texts, ["corregido", "sin minuto"]);
    }
}
