-- 資産管理。株式・投資信託の売買と現金の入出金から、日次の資産額を portfolio_snapshots に記録する。

-- 銘柄。株式は Yahoo Finance のシンボル（7203.T、AAPL）、投信は三菱UFJアセットマネジメントの
-- ファンドコード（252634）で価格を取りに行く。
CREATE TABLE instruments (
    id          bigserial PRIMARY KEY,
    kind        text NOT NULL CHECK (kind IN ('stock', 'fund')),
    name        text NOT NULL CHECK (length(name) BETWEEN 1 AND 200),
    source      text NOT NULL CHECK (source IN ('yahoo', 'mufg')),
    source_code text NOT NULL,
    currency    text NOT NULL CHECK (currency IN ('JPY', 'USD')),
    created_at  timestamptz NOT NULL DEFAULT now(),
    UNIQUE (source, source_code)
);

-- 日次の価格。株式は終値（その銘柄の通貨）、投信は 1 口あたりの基準価額（基準価額 / 10000）。
CREATE TABLE daily_prices (
    instrument_id bigint NOT NULL REFERENCES instruments (id) ON DELETE CASCADE,
    price_date    date NOT NULL,
    price         numeric(18,6) NOT NULL CHECK (price > 0),
    fetched_at    timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (instrument_id, price_date)
);

-- 株式分割。過去の取引の数量を今の株数に直して評価する。
CREATE TABLE splits (
    instrument_id bigint NOT NULL REFERENCES instruments (id) ON DELETE CASCADE,
    split_date    date NOT NULL,
    numerator     numeric(18,6) NOT NULL CHECK (numerator > 0),
    denominator   numeric(18,6) NOT NULL CHECK (denominator > 0),
    PRIMARY KEY (instrument_id, split_date)
);

-- 為替。USDJPY は 1 ドルあたりの円。
CREATE TABLE fx_rates (
    pair       text NOT NULL,
    rate_date  date NOT NULL,
    rate       numeric(18,6) NOT NULL CHECK (rate > 0),
    fetched_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (pair, rate_date)
);

-- 定期購入。毎月 day_of_month 日（0 なら月末、月に無い日は月末）に amount 円で投信を買う。
CREATE TABLE recurring_purchases (
    id            bigserial PRIMARY KEY,
    instrument_id bigint NOT NULL REFERENCES instruments (id) ON DELETE CASCADE,
    amount        numeric(18,2) NOT NULL CHECK (amount > 0),
    day_of_month  integer NOT NULL CHECK (day_of_month BETWEEN 0 AND 31),
    start_month   date NOT NULL CHECK (date_trunc('month', start_month) = start_month),
    end_month     date CHECK (end_month IS NULL OR date_trunc('month', end_month) = end_month),
    created_at    timestamptz NOT NULL DEFAULT now()
);

-- 売買。trade_date は約定日。unit_price は 1 株・1 口あたりの価格（投信は基準価額 / 10000）。
CREATE TABLE transactions (
    id              bigserial PRIMARY KEY,
    instrument_id   bigint NOT NULL REFERENCES instruments (id) ON DELETE CASCADE,
    kind            text NOT NULL CHECK (kind IN ('buy', 'sell')),
    trade_date      date NOT NULL,
    unit_price      numeric(18,6) NOT NULL CHECK (unit_price > 0),
    quantity        numeric(20,6) NOT NULL CHECK (quantity > 0),
    fee             numeric(18,4) NOT NULL DEFAULT 0 CHECK (fee >= 0),
    note            text NOT NULL DEFAULT '',
    recurring_id    bigint REFERENCES recurring_purchases (id) ON DELETE SET NULL,
    -- 定期購入の月（月初の日付）。同じ定期購入の同じ月を二重に計上しない。
    recurring_month date,
    created_at      timestamptz NOT NULL DEFAULT now(),
    CHECK ((recurring_id IS NULL) = (recurring_month IS NULL)),
    UNIQUE (recurring_id, recurring_month)
);
CREATE INDEX transactions_instrument ON transactions (instrument_id, trade_date);

-- 現金の入出金。amount は符号付き（入金は正、出金は負）。
CREATE TABLE cash_transactions (
    id         bigserial PRIMARY KEY,
    currency   text NOT NULL CHECK (currency IN ('JPY', 'USD')),
    entry_date date NOT NULL,
    amount     numeric(18,2) NOT NULL CHECK (amount <> 0),
    note       text NOT NULL DEFAULT '',
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX cash_transactions_entry_date ON cash_transactions (entry_date);

-- 日次の資産スナップショット（円建て）。チャートはここを読む。
-- ドル建ての表示は、この値をその日の USDJPY で割って出す。
CREATE TABLE portfolio_snapshots (
    snapshot_date  date PRIMARY KEY,
    cash_jpy       numeric(20,2) NOT NULL,
    securities_jpy numeric(20,2) NOT NULL,
    total_jpy      numeric(20,2) NOT NULL,
    computed_at    timestamptz NOT NULL DEFAULT now()
);
