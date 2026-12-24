use gemini_web_acp::acp::run_acp_stdio;
use gemini_web_acp::cli::{help_text, parse_args, Command};
use gemini_web_acp::config::{version_string, AppConfig};
use gemini_web_acp::gemini_web::{run_doctor, run_launch_chrome};
use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let cmd = match parse_args(std::env::args()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Error: {}", e);
            return ExitCode::from(2);
        }
    };

    match cmd {
        Command::Version => {
            println!("{}", version_string());
            ExitCode::SUCCESS
        }
        Command::Help => {
            print!("{}", help_text());
            ExitCode::SUCCESS
        }
        Command::LaunchChrome(args) => match run_launch_chrome(&args) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("Error: {}", e);
                ExitCode::from(1)
            }
        },
        Command::Doctor(args) => match run_doctor(&args).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("Error: {}", e);
                ExitCode::from(1)
            }
        },
        Command::Acp(args) => {
            let app_cfg: AppConfig = args.into();
            match run_acp_stdio(app_cfg).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("[gemini-web-acp] fatal error: {}", e);
                    ExitCode::from(1)
                }
            }
        }
    }
}
