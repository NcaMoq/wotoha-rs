# AutoMix live corpus evaluator

This evaluator downloads public tracks, analyzes them, renders transition previews, and applies identity and quality gates. It is not part of the default test suite and must not be run against private media.

Network use requires both an environment flag and a command-line flag:

~~~sh
export WOTOHA_AUTOMIX_CORPUS_ALLOW_NETWORK=1
export WOTOHA_YTDLP_PATH="$(command -v yt-dlp)"
cargo run -p wotoha-app --bin automix_corpus -- --allow-network
~~~

Use the tool's help for manifest and report options. Downloads, cache, previews, and reports are created under a unique system temporary directory and removed by default. Use the keep-artifacts option only for investigation; keep retained output outside Git.

A failed acquisition or quality gate exits non-zero. Tests use generated audio and local HTTP fixtures; they do not use the public network.
