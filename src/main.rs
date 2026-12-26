use gemini_web_acp::acp::run_acp_stdio;
use gemini_web_acp::autostart::run_autostart_cli;
use gemini_web_acp::cli::{help_text_for, parse_args, Command};
use gemini_web_acp::config::{persist_current_exe_path, version_string, AppConfig};
use gemini_web_acp::gemini_web::{run_doctor, run_launch_chrome};
use gemini_web_acp::sync_deletes::run_sync_deletes_cli;
use gemini_web_acp::usage::run_usage;
use gemini_web_acp::watch_deletes::run_watch_deletes_cli;
use gemini_web_acp::window_ctrl::{hide_chrome_windows, show_chrome_windows};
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
        Command::Help(topic) => {
            print!("{}", help_text_for(topic.as_deref()));
            ExitCode::SUCCESS
        }
        Command::LaunchChrome(args) => match run_launch_chrome(&args).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("Error: {}", e);
                ExitCode::from(1)
            }
        },
        Command::HideChrome(args) => match hide_chrome_windows(&args.cdp_url, &args.data_dir) {
            Ok(summary) => {
                println!(
                    "Hidden {} dedicated Chrome window(s) (PID {:?}) off-taskbar at ({}, {}, {}x{}).",
                    summary.affected_windows,
                    summary.matched_pids,
                    summary.target_rect.x,
                    summary.target_rect.y,
                    summary.target_rect.width,
                    summary.target_rect.height
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("Error: {}", e);
                ExitCode::from(1)
            }
        },
        Command::ShowChrome(args) => match show_chrome_windows(&args.cdp_url, &args.data_dir) {
            Ok(summary) => {
                println!(
                    "Restored {} dedicated Chrome window(s) (PID {:?}) on-screen at ({}, {}, {}x{}).",
                    summary.affected_windows,
                    summary.matched_pids,
                    summary.target_rect.x,
                    summary.target_rect.y,
                    summary.target_rect.width,
                    summary.target_rect.height
                );
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("Error: {}", e);
                ExitCode::from(1)
            }
        },
        Command::Doctor(args) => {
            persist_current_exe_path(&args.data_dir);
            match run_doctor(&args).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("Error: {}", e);
                    ExitCode::from(1)
                }
            }
        }
        Command::Usage(args) => {
            persist_current_exe_path(&args.data_dir);
            match run_usage(&args).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("Error: {}", e);
                    ExitCode::from(1)
                }
            }
        }
        Command::SyncDeletes(args) => {
            if !args.history {
                persist_current_exe_path(&args.data_dir);
            }
            match run_sync_deletes_cli(&args).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("Error: {}", e);
                    ExitCode::from(1)
                }
            }
        }
        Command::WatchDeletes(args) => {
            persist_current_exe_path(&args.data_dir);
            match run_watch_deletes_cli(&args).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("Error: {}", e);
                    ExitCode::from(1)
                }
            }
        }
        Command::Autostart(args) => match run_autostart_cli(&args).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("Error: {}", e);
                ExitCode::from(1)
            }
        },
        Command::Acp(args) => {
            let app_cfg: AppConfig = args.into();
            if !app_cfg.mock {
                persist_current_exe_path(&app_cfg.data_dir);
            }
            let code = match run_acp_stdio(app_cfg).await {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("[gemini-web-acp] fatal error: {}", e);
                    1
                }
            };
            let _ = std::io::Write::flush(&mut std::io::stdout());
            let _ = std::io::Write::flush(&mut std::io::stderr());
            // Exit deterministically so no detached stdin reader thread or lingering
            // blocking syscall can stall Tokio runtime shutdown on Windows.
            std::process::exit(code);
        }
    }
}
