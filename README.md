# portfolio

株式・投資信託・現金の資産を記録し、日次の資産額をグラフで見るサービスです（Rust）。
画面は [dashboard](https://github.com/home-lab-ksera/dashboard) の「資産」（`/portfolio`）にあります。
home-lab-k8s の Deployment `portfolio`（`--serve`）と CronJob `portfolio-batch`（`--batch`、毎日 08:30 JST）として動きます。

## 動き

- 株式は Yahoo Finance の日足の終値と株式分割を取ります（`7203.T`、`AAPL` など）。
- 投資信託は三菱UFJアセットマネジメントの公式チャートデータから基準価額を取ります（eMAXIS Slim など。ファンドコードは 6 桁）。
  例: 国内株式（TOPIX）`252634`、先進国株式インデックス（除く日本）`252653`、新興国株式インデックス `252878`、米国株式(S&P500) `253266`。
- 楽天投信投資顧問の投信は、公式サイトの基準価額 CSV（`/assets/csv/chart_<6桁>.csv`、Shift_JIS）から取ります。
  例: 楽天・全米株式インデックス・ファンド（楽天・VTI）`100033`。CSV にファンド名が無いため、登録時に名前を指定します。
- 為替は Yahoo Finance の `JPY=X`（USDJPY、1 ドルあたりの円）を使います。
- 日次のバッチ（`--batch`）が、銘柄の価格・分割、為替、定期購入の計上、日次スナップショットの再計算を行います。
  1 つの取得先が失敗しても残りを処理し、終了コード 1 で失敗を通知します（`KubernetesCronJobFailed`）。
- 取引・現金・定期購入・銘柄を画面から変えたときは、その場で定期購入を計上し、スナップショットを作り直します。

### 資産額の計算

- 数量は株式分割を今の株数に直して数えます（分割前の 1 株は分割後に ratio 株）。平均取得単価も分割後の株数で割ります。
- 投資信託は 1 口あたりの価格（基準価額 / 10000）で保存し、数量は口数です。金額で買ったときは、その日（休日なら翌営業日）の
  基準価額から口数を出します。分配金は基準価額に反映されるものとして扱います（再投資の口数は足しません）。
- 株式の配当は自動では記録しません。現金の入出金として登録します。
- 現金は JPY と USD の入出金履歴から残高を出します。株や投信の購入とは連動しません（購入したら現金の出金も登録します）。
- 日次のスナップショットは円建て（`portfolio_snapshots`）で保存します。休場日は直前の終値・基準価額を使い、現金は入出金の累計です。
  ドル建ての表示は、その日の USDJPY で円建ての値を割って出します。
- 評価損益は、保有分の評価額から取得額（買った金額 + 手数料、売った分は平均単価で減らす）を引いたものです。

### 定期購入

`recurring_purchases` に、投信・金額・毎月の日（1〜31、0 は月末、月に無い日は月末）・開始月・終了月（任意）を登録します。
バッチは毎月、その日（休日なら翌営業日）の基準価額で買った取引を `transactions` に作ります。同じ月は二重に作りません。
過去の開始月を指定すると、その月からの分をさかのぼって作ります。ルールを消しても作った取引は残ります。

## API

dashboard の `/portfolio/api/` から同じ Origin で呼びます（Gateway が `/api/` に書き換える）。
GET 以外は、同じ Origin・`X-Requested-With: portfolio`・`Content-Type: application/json`（DELETE は不要）の要求だけを受け付けます。

| メソッドとパス | 内容 |
|---|---|
| `GET /api/portfolio?currency=JPY\|USD&period=1m\|3m\|6m\|1y\|3y\|all` | 概要（総資産・現金・有価証券・取得額・評価損益）、現金残高、保有銘柄、日次の系列 |
| `GET /api/instruments`、`POST /api/instruments` | 銘柄の一覧と登録（`{"kind":"stock","code":"7203.T"}`、`{"kind":"fund","code":"252634"}`、楽天投信は `{"kind":"fund","code":"100033","source":"rakuten","name":"..."}`）。登録時に価格を取り込む |
| `DELETE /api/instruments/{id}` | 取引が無い銘柄を削除 |
| `GET /api/transactions`、`POST /api/transactions` | 売買の一覧と登録。株式は単価と数量、投信の買いは金額か単価と数量、売りは数量を渡す |
| `DELETE /api/transactions/{id}` | 取引を削除 |
| `GET /api/cash`、`POST /api/cash`、`DELETE /api/cash/{id}` | 現金の残高と入出金（`amount` は符号付き） |
| `GET /api/recurring`、`POST /api/recurring`、`DELETE /api/recurring/{id}` | 定期購入の一覧と登録・削除 |
| `GET /health` | ヘルスチェック（DB には接続しない） |

`POST /api/transactions` の例:

```json
{"instrument_id": 1, "kind": "buy", "trade_date": "2024-03-15", "amount": 30000}
{"instrument_id": 2, "kind": "buy", "trade_date": "2024-01-10", "unit_price": 2500, "quantity": 100, "fee": 0}
```

単価を省略すると、その日（休日なら翌営業日）の価格を使います。投信の単価は 1 口あたり（基準価額 / 10000）です。

## テーブル

```sql
instruments (id, kind, name, source, source_code, currency)
daily_prices (instrument_id, price_date, price)          -- 投信は基準価額 / 10000
splits (instrument_id, split_date, numerator, denominator)
fx_rates (pair, rate_date, rate)                          -- USDJPY
transactions (id, instrument_id, kind, trade_date, unit_price, quantity, fee, note,
              recurring_id, recurring_month)
cash_transactions (id, currency, entry_date, amount, note)
recurring_purchases (id, instrument_id, amount, day_of_month, start_month, end_month)
portfolio_snapshots (snapshot_date, cash_jpy, securities_jpy, total_jpy)
```

## 設定

| 環境変数 | 既定値 | 用途 |
|---|---|---|
| `PGHOST`・`PGDATABASE`・`PGUSER`・`PGPASSWORD`・`PGSSLROOTCERT` | | PostgreSQL（verify-full）。`DATABASE_URL` があればそちらを使う |
| `PGPOOL_MAX` | `2` | 接続の上限（1〜5） |
| `LISTEN_ADDR` | `0.0.0.0:3000` | HTTP の待ち受け |
| `YAHOO_BASE_URL`・`MUFG_BASE_URL`・`RAKUTEN_BASE_URL` | 公式の URL | 取得先の上書き（テスト用） |
| `REQUEST_INTERVAL_MS` | `1000` | バッチで取得先への要求の間隔 |
| `USER_AGENT` | `portfolio/0.1 (...)` | 取得先に送る User-Agent |

## 開発と検証

```bash
cargo build --locked
cargo test --locked
# PostgreSQL を使うテスト（隔離した DB を渡す）
TEST_DATABASE_URL=postgres://postgres:test-only@127.0.0.1:5432/portfolio_test cargo test --locked -- --ignored --test-threads=1
docker build -t portfolio:ci . && bash scripts/smoke.sh portfolio:ci
# ローカルで実行
DATABASE_URL=postgres://... cargo run -- --migrate
DATABASE_URL=postgres://... cargo run -- --batch
DATABASE_URL=postgres://... cargo run -- --serve
```

## CI と配布

[build-and-push-portfolio.yml](.github/workflows/build-and-push-portfolio.yml) が fmt・clippy・cargo-audit・テスト（PostgreSQL を含む）を行い、
main への push で home-lab-k8s の共通 workflow が Harbor の `sandbox/portfolio` に公開します。
本番の配置は [home-lab-k8s のアプリ一覧](https://github.com/home-lab-ksera/home-lab-k8s/blob/main/docs/apps.md) を参照してください。
