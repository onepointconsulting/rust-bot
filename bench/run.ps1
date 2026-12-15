$env:PYTHONPATH = "C:\development\onepoint\rust-bot\bench"
harbor run -d terminal-bench/terminal-bench@4.1.0 -e modal -a harbor_agent:RustBotAgent `
  --ak binary_path=C:/temp/rust-bot-linux-release/rust-bot `
  --ak api_base=https://gil-fernandes--rust-bot-vllm-serve.us-east.modal.run/v1 `
  --ak context_window_tokens=49152 `
  --ae RUST_BOT_API_KEY=<key> -k 1 --n-tasks 4
