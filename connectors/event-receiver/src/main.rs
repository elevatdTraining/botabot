//! The event receiver: a Lambda behind a function URL. The webhook signature is the auth.

mod handler;
mod secrets;

use std::time::SystemTime;

use lambda_http::{Body, Error, Request, Response, run, service_fn};

fn env(name: &str) -> Result<String, Error> {
    std::env::var(name).map_err(|_| format!("{name} is not set").into())
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .format_timestamp(None)
        .format_target(false)
        .init();

    let queue_url = env("QUEUE_URL")?;
    let linear_arn = env("SECRET_LINEAR_ARN")?;
    let github_arn = env("SECRET_GITHUB_ARN")?;
    let config = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
    let secrets = secrets::SecretsManager::new(aws_sdk_secretsmanager::Client::new(&config), linear_arn, github_arn);
    let queue = secrets::Sqs::new(aws_sdk_sqs::Client::new(&config), queue_url);

    run(service_fn(|req: Request| {
        let (secrets, queue) = (&secrets, &queue);
        async move {
            let (parts, body) = req.into_parts();
            let bytes: &[u8] = match &body {
                Body::Empty => &[],
                Body::Text(s) => s.as_bytes(),
                Body::Binary(b) => b,
            };
            let status =
                handler::handle(parts.uri.path(), &parts.headers, bytes, SystemTime::now(), secrets, queue).await;
            Ok::<_, Error>(Response::builder().status(status).body(Body::Empty)?)
        }
    }))
    .await
}
