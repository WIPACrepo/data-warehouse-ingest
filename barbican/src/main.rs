use barbican::serve;
use common::{db_setup, logging_setup, start_metrics_server};

#[tokio::main]
async fn main() {
    logging_setup(env!("CARGO_CRATE_NAME"));

    // set up prometheus
    start_metrics_server(3001)
        .await
        .expect("Failed to start metrics server");

    // get db
    let env_or = |name: &str, default: &str| std::env::var(name).unwrap_or(default.to_string());
    let db_url = env_or("DATABASE_URL", "mongodb://localhost:27017");
    let db_name = env_or("DATABASE_NAME", "data-warehouse-ingress");
    let client = db_setup(&db_url, &db_name)
        .await
        .expect("Failed to connect to MongoDB");

    // run it
    serve(client, &db_name, "127.0.0.1:3000").await
}
