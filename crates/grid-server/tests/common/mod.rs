use sqlx::postgres::PgPoolOptions;
use sqlx::PgPool;
use uuid::Uuid;

const DEFAULT_TEST_DB_URL: &str = "postgres://grid:grid_dev_pass@127.0.0.1:5432/grid";

pub struct TestDb {
    pub pool: PgPool,
    admin_url: String,
    db_name: String,
}

impl TestDb {
    pub async fn new() -> Self {
        let admin_url = std::env::var("GRID_TEST_DATABASE_URL")
            .unwrap_or_else(|_| DEFAULT_TEST_DB_URL.to_string());
        let db_name = format!("grid_test_{}", Uuid::now_v7().simple());
        let db_url = replace_database_name(&admin_url, &db_name);

        let admin_pool = PgPoolOptions::new()
            .max_connections(2)
            .connect(&admin_url)
            .await
            .expect("failed to connect to admin Postgres database");

        let create_sql = format!(r#"CREATE DATABASE "{db_name}""#);
        sqlx::query(&create_sql)
            .execute(&admin_pool)
            .await
            .expect("failed to create isolated test database");
        admin_pool.close().await;

        let pool = match grid_server::connect_and_migrate(&db_url).await {
            Ok(pool) => pool,
            Err(err) => {
                drop_database(&admin_url, &db_name).await;
                panic!("failed to connect and migrate test database {db_name}: {err}");
            }
        };

        Self {
            pool,
            admin_url,
            db_name,
        }
    }

    #[allow(dead_code)]
    pub fn url(&self) -> String {
        replace_database_name(&self.admin_url, &self.db_name)
    }

    pub async fn cleanup(self) {
        self.pool.close().await;
        drop_database(&self.admin_url, &self.db_name).await;
    }
}

async fn drop_database(admin_url: &str, db_name: &str) {
    let admin_pool = PgPoolOptions::new()
        .max_connections(1)
        .connect(admin_url)
        .await
        .expect("failed to reconnect to admin Postgres database for cleanup");
    let drop_sql = format!(r#"DROP DATABASE IF EXISTS "{db_name}" WITH (FORCE)"#);
    sqlx::query(&drop_sql)
        .execute(&admin_pool)
        .await
        .expect("failed to drop test database");
    admin_pool.close().await;
}

fn replace_database_name(url: &str, db_name: &str) -> String {
    let (without_query, query) = match url.split_once('?') {
        Some((base, q)) => (base, Some(q)),
        None => (url, None),
    };
    let (scheme, rest) = without_query
        .split_once("://")
        .expect("database URL must contain scheme");
    let (authority, _path) = rest
        .split_once('/')
        .expect("database URL must contain database path");
    match query {
        Some(q) => format!("{scheme}://{authority}/{db_name}?{q}"),
        None => format!("{scheme}://{authority}/{db_name}"),
    }
}
