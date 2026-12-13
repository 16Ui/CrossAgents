//! Apply the delivery and history upgrades to a populated 0024 database.
use crossagents_store_sqlite::sqlx::{self, Connection, SqliteConnection};

#[tokio::test]
async fn upgrade_backfills_out_of_order_turns_and_keeps_private_queued_prompts() {
    let mut db = SqliteConnection::connect("sqlite::memory:").await.unwrap();
    for sql in [
        include_str!("../migrations/0001_init.sql"),
        include_str!("../migrations/0023_deliveries.sql"),
        include_str!("../migrations/0024_event_history.sql"),
        r#"INSERT INTO events(id,ts,schema,type,data) VALUES
          ('1','now',1,'agent.input','{"id":"a","message_id":"one"}'),
          ('2','now',1,'agent.input','{"id":"a","message_id":"two"}');
          INSERT INTO deliveries VALUES ('one','a','c1',1,'private',8),('two','a','c2',2,'gone',9);
          INSERT INTO events(id,ts,schema,type,data) VALUES
          ('3','now',1,'agent.turn_started','{"id":"a","message_id":"two"}'),
          ('4','now',1,'agent.output','{"id":"a","text":"ok"}'),
          ('5','now',1,'agent.turn_completed','{"id":"a","message_id":"two","stop_reason":"end_turn"}');"#,
        include_str!("../migrations/0025_dispatch.sql"),
        include_str!("../migrations/0026_turn_index.sql"),
    ] {
        sqlx::raw_sql(sql).execute(&mut db).await.unwrap();
    }
    let receipts = sqlx::query_as::<_, (String, Option<String>, i64)>(
        "SELECT state,prompt_override,priority FROM deliveries ORDER BY seq",
    )
    .fetch_all(&mut db)
    .await
    .unwrap();
    assert_eq!(
        receipts,
        vec![
            ("queued".into(), Some("private".into()), 8),
            ("completed".into(), None, 0)
        ]
    );
    let before = sqlx::query_scalar::<_, i64>("SELECT owner FROM history_links ORDER BY seq")
        .fetch_all(&mut db)
        .await
        .unwrap();
    assert_eq!(before, [1, 2, 2, 2, 2]);
    sqlx::raw_sql(r#"BEGIN;
        INSERT INTO events(id,ts,schema,type,data) VALUES ('6','now',1,'agent.turn_started','{"id":"a","message_id":"one"}');
        ROLLBACK;"#).execute(&mut db).await.unwrap();
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM history_links")
            .fetch_one(&mut db)
            .await
            .unwrap(),
        5
    );
    assert_eq!(
        sqlx::query_scalar::<_, String>("SELECT state FROM deliveries WHERE message='one'")
            .fetch_one(&mut db)
            .await
            .unwrap(),
        "queued"
    );
}
