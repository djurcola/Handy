use clap::Parser;
use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Parser, Debug, Clone, Default)]
#[command(name = "handy", about = "Handy - Speech to Text")]
pub struct CliArgs {
    /// Start with the main window hidden
    #[arg(long)]
    pub start_hidden: bool,

    /// Disable the system tray icon
    #[arg(long)]
    pub no_tray: bool,

    /// Toggle transcription on/off (sent to running instance)
    #[arg(long)]
    pub toggle_transcription: bool,

    /// Toggle transcription with post-processing on/off (sent to running instance)
    #[arg(long)]
    pub toggle_post_process: bool,

    /// Cancel the current operation (sent to running instance)
    #[arg(long)]
    pub cancel: bool,

    /// Enable debug mode with verbose logging
    #[arg(long)]
    pub debug: bool,

    /// Transcribe this WAV (16 kHz mono) headlessly and exit. Runs the same
    /// batch transcription path as the app — no mic, no VAD, no download
    /// (the model must already be installed).
    #[arg(short = 'f', long, value_name = "WAV", conflicts_with = "serve")]
    pub transcribe_file: Option<PathBuf>,

    /// Run a long-lived transcription HTTP server on ADDR. Use an explicit
    /// loopback address such as 127.0.0.1:8765. Non-loopback binds require
    /// HANDY_SERVER_TOKEN. HANDY_SERVER_MAX_BODY_MIB sets the upload limit
    /// (default 100, maximum 1024). The selected model is preloaded and reused.
    #[arg(
        long,
        value_name = "ADDR",
        conflicts_with_all = ["transcribe_file", "list_devices", "list_models"]
    )]
    pub serve: Option<SocketAddr>,

    /// Post-process --transcribe-file output with the configured provider,
    /// model, credentials, and selected prompt.
    #[arg(long, requires = "transcribe_file")]
    pub post_process: bool,

    /// Override configured custom words for this --transcribe-file invocation.
    /// May be repeated. Requires --post-process.
    #[arg(
        long,
        value_name = "WORD",
        action = clap::ArgAction::Append,
        requires_all = ["transcribe_file", "post_process"]
    )]
    pub custom_word: Vec<String>,

    /// Override the selected post-processing prompt for this invocation.
    /// Supports literal ${output} and ${custom_words} placeholders.
    #[arg(
        long,
        value_name = "PROMPT",
        requires_all = ["transcribe_file", "post_process"]
    )]
    pub post_process_prompt: Option<String>,

    /// Model id to load for --transcribe-file or --serve (default: the selected model).
    #[arg(long)]
    pub model: Option<String>,

    /// Hard-select the compute device for --transcribe-file or --serve by its registry
    /// index (see --list-devices). Omit to use the persisted accelerator
    /// setting. transcribe-cpp (whisper-family) models only.
    #[arg(long, value_name = "N")]
    pub device_index: Option<usize>,

    /// List the transcribe-cpp compute devices (with indices) and exit.
    #[arg(long)]
    pub list_devices: bool,

    /// List the available models (with ids) and exit. Pass an id to --model.
    /// Honors --json for machine-readable output.
    #[arg(long)]
    pub list_models: bool,

    /// Repeat the transcription N times (best_ms reports the fastest run).
    #[arg(long, value_name = "N")]
    pub repeat: Option<usize>,

    /// Emit --transcribe-file results as JSON.
    #[arg(long)]
    pub json: bool,
}

#[cfg(test)]
mod tests {
    use super::CliArgs;
    use clap::Parser;

    #[test]
    fn parses_headless_post_process_overrides() {
        let args = CliArgs::try_parse_from([
            "handy",
            "--transcribe-file",
            "input.wav",
            "--post-process",
            "--custom-word",
            "Handy",
            "--custom-word",
            "Tauri",
            "--post-process-prompt",
            "Clean ${output} using ${custom_words}",
        ])
        .unwrap();

        assert!(args.post_process);
        assert_eq!(args.custom_word, ["Handy", "Tauri"]);
        assert_eq!(
            args.post_process_prompt.as_deref(),
            Some("Clean ${output} using ${custom_words}")
        );
    }

    #[test]
    fn post_process_requires_transcribe_file() {
        let error = CliArgs::try_parse_from(["handy", "--post-process"]).unwrap_err();
        assert_eq!(error.exit_code(), 2);
    }

    #[test]
    fn overrides_require_post_process() {
        for option in ["--custom-word", "--post-process-prompt"] {
            let error = CliArgs::try_parse_from([
                "handy",
                "--transcribe-file",
                "input.wav",
                option,
                "value",
            ])
            .unwrap_err();
            assert_eq!(error.exit_code(), 2);
        }
    }

    #[test]
    fn parses_server_address() {
        let args = CliArgs::try_parse_from(["handy", "--serve", "127.0.0.1:8765"]).unwrap();
        assert_eq!(args.serve.unwrap().to_string(), "127.0.0.1:8765");
    }

    #[test]
    fn serve_requires_an_address() {
        assert_eq!(
            CliArgs::try_parse_from(["handy", "--serve"])
                .unwrap_err()
                .exit_code(),
            2
        );
    }

    #[test]
    fn serve_conflicts_with_one_shot_commands() {
        for option in ["--transcribe-file", "--list-devices", "--list-models"] {
            let mut args = vec!["handy", "--serve", "127.0.0.1:8765", option];
            if option == "--transcribe-file" {
                args.push("input.wav");
            }
            assert_eq!(CliArgs::try_parse_from(args).unwrap_err().exit_code(), 2);
        }
    }
}
