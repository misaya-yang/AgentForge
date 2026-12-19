#[tokio::main]
async fn main() {
    let result = match ai_platform_eval::cli::Args::parse(std::env::args().skip(1), &[]) {
        Ok(args) => ai_platform_eval::task_bundle::cli::run(args).await,
        Err(e) => Err(e),
    };
    match result {
        Ok((value, code)) => {
            println!("{}", serde_json::to_string_pretty(&value).unwrap());
            std::process::exit(code);
        }
        Err(err) => {
            eprintln!("task_bundle failed: {err}");
            std::process::exit(1);
        }
    }
}
