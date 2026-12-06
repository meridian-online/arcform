CREATE TABLE local_data AS SELECT * FROM 'Data/Raw.csv';
CREATE TABLE glob_data AS SELECT * FROM 'Data/*.parquet';
CREATE TABLE remote_data AS SELECT * FROM 'https://Example.Org/Feed.csv';
CREATE TABLE quoted_table AS SELECT * FROM "QuotedTable";
