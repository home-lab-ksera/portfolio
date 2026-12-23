# AGENTS.md

- 応答・コードコメントは日本語を優先。
- Rust の版は `rust-toolchain.toml` が正。変更後は `cargo fmt`、`cargo clippy --all-targets -- -D warnings`、`cargo test --locked` を実行する。
- DB を使うテストは `#[ignore]` で、`TEST_DATABASE_URL` に隔離した DB を渡して `--ignored --test-threads=1` で実行する。テストは public スキーマを作り直す。
- 価格の取得元は Yahoo Finance（株式・為替）、三菱UFJアセットマネジメントのチャートデータ、楽天投信投資顧問の基準価額 CSV（投信）だけにする。任意の URL へ接続する API は作らない。
- 資産の値は円建てで `portfolio_snapshots` に保存し、ドル建てはその日の USDJPY で割って出す。取引・現金・定期購入・銘柄を変えたらスナップショットを作り直す。
- 取得先を足したら home-lab-k8s の `allow-portfolio-https` にもドメインを足す。
