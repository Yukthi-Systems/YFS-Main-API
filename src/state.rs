use crate::handlers::jobs::{remove_expired_file_locks, delete_trash_after_30_days, delete_orphaned_files};
use crate::models::initial::{AppSettings, RedisSettings, PgSettings, RmqSettings, ApiSettings};
use deadpool_postgres::{Manager, RecyclingMethod, Pool as PgPool};
use redis::{Client, aio::MultiplexedConnection};
use tracing_appender::non_blocking::WorkerGuard;
use deadpool::{managed::Timeouts, Runtime};
use actix_web::web::Data as webData;
use tokio_postgres::{Config, NoTls};
use tracing_subscriber::{
    fmt,
    layer::SubscriberExt,
    util::SubscriberInitExt,
    EnvFilter,
};
use std::sync::LazyLock;
use std::time::Duration;



pub struct AppState {
    pub pg_pool: PgPool,
    pub redis_cache: MultiplexedConnection,
}


pub static API_SETTINGS: LazyLock<ApiSettings> = LazyLock::new(|| {
    ApiSettings::from_env()
});


pub static RMQ_SETTINGS: LazyLock<RmqSettings> = LazyLock::new(|| {
    RmqSettings::from_env()
});


async fn warm_pool(pool: &PgPool, pg: &PgSettings) {
    // Warm pool to avoid first-hit latency
    if !pg.warm_pool {
        // Return early if warm pool is not enabled
        return;
    }

    let warm_n = pg.max_pool_size.min(pg.warm_pool_size);
    let mut ok = 0;

    for _ in 0..warm_n {
        match pool.get().await {
            Ok(client) => {
                let _ = client.simple_query("SELECT 1").await;
                ok += 1;
            }
            Err(_) => {
                tracing::warn!("Pool warm-up: failed to get a connection");
            }
        }
    }

    // Log the warm-up results
    if ok == 0 {
        tracing::warn!("Pool warm-up failed, all attempts to get a connection were unsuccessful: {warm_n}");
    } else {
        tracing::info!("Pool warm-up: {ok} conns warmed up out of {warm_n}. Success rate: {:.2}%", ok as f64 / warm_n as f64 * 100.0);
    }
}


fn build_pg_config(settings: &PgSettings) -> Config {
    // Initialize the Postgres configuration
    let mut cfg: Config = settings.url.parse::<Config>().expect("invalid POSTGRES_DB_URL");
    cfg.application_name("rust-api");
    cfg.connect_timeout(Duration::from_secs(settings.conn_timeout));

    cfg
}


fn init_pg_pool(pg_settings: &PgSettings) -> PgPool {
    // Get the Postgres base configuration
    let cfg: Config = build_pg_config(pg_settings);
    let mgr = Manager::from_config(
        cfg,
        NoTls,
        deadpool_postgres::ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        },
    );

    let pool = PgPool::builder(mgr)
        .max_size(pg_settings.max_pool_size)
        .runtime(Runtime::Tokio1)
        .timeouts(Timeouts {
            // how long to wait for an idle connection from the pool
            wait: Some(Duration::from_secs(pg_settings.wait_timeout)),
            // how long to spend creating a new connection (if pool can grow)
            create: Some(Duration::from_secs(pg_settings.new_connection_timeout)),
            // how long to spend recycling/validating a connection
            recycle: Some(Duration::from_secs(pg_settings.recycle_timeout)),
        })
        .build()
        .expect("failed to build pg pool");

    tracing::info!("Postgres pool initialized (max_pool_size={})", pg_settings.max_pool_size);
    pool
}


async fn init_redis(redis_settings: &RedisSettings) -> MultiplexedConnection {
    let client = Client::open(redis_settings.url.clone()).expect("Failed to create Redis client");

    let mut conn = client.get_multiplexed_async_connection().await.expect("Failed to connect to Redis");

    let pong: String = redis::cmd("PING").query_async(&mut conn).await.expect("Failed to ping Redis");
    if pong != "PONG" {
        tracing::warn!("Unexpected PING response from Redis: {}", pong);
        panic!("Failed to connect to Redis");
    }

    conn
}


pub fn cors_allowed_origin_fn(origin: &actix_web::http::header::HeaderValue, _: &actix_web::dev::RequestHead) -> bool {
    let origin_str = origin.to_str().unwrap_or("");
    let allowed_origins = &API_SETTINGS.allowed_origins;

    if allowed_origins.iter().any(|item| item == "*") {
        return true;
    }

    allowed_origins.iter().any(|item| item == origin_str)
}


fn start_background_jobs(pg_pool: PgPool) {
    // Remove Lock on File
    tokio::spawn(remove_expired_file_locks(pg_pool.clone()));

    // Delete Trash after 30 days
    tokio::spawn(delete_trash_after_30_days(pg_pool.clone()));

    // Delete Orphaned Files
    tokio::spawn(delete_orphaned_files(pg_pool.clone()));
}


pub async fn initialize() -> webData<AppState> {
    // Preparing to start the server by collecting environment variables
    let app_settings: AppSettings = AppSettings::from_env();

    // Initialize the Postgres client
    let postgres_state = init_pg_pool(&app_settings.pg_settings);

    // Warm up the connection pool if enabled
    warm_pool(&postgres_state, &app_settings.pg_settings).await;

    // Initialize Redis client
    let redis_client = init_redis(&app_settings.redis_settings).await;

    start_background_jobs(postgres_state.clone());

    // Wrap the state of the application and share it
    webData::new(AppState {
        pg_pool: postgres_state,
        redis_cache: redis_client,
    })
}


pub fn logging_init() -> WorkerGuard {
    let (writer, guard) = tracing_appender::non_blocking(std::io::stdout());

    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info"));

    tracing_subscriber::registry()
        .with(filter)
        .with(
            fmt::layer()
                .with_writer(writer)
                .with_target(true)
                .with_thread_ids(true)
                .with_thread_names(true),
        )
        .init();

    guard
}
