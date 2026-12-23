-- 楽天投信投資顧問の投信の基準価額を取る取得元を足す。
ALTER TABLE instruments DROP CONSTRAINT instruments_source_check;
ALTER TABLE instruments ADD CONSTRAINT instruments_source_check CHECK (source IN ('yahoo', 'mufg', 'rakuten'));
