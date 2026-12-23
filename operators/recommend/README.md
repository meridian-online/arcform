# recommend

Recommends items to users from the ratings they have already given. `op: recommend@1` reads a Parquet file of user, item and rating rows, learns from it with [Surprise](https://surpriselib.com), and writes the items each user has not rated that the model expects them to rate highest. With `predictions` it also writes a predicted rating for each row of a table of `pairs`, or, without `pairs`, for every user and item that have no rating together.

The ratings are what people said on a scale, such as one to five stars. Clicks, views or purchases with no score are a different problem, which these algorithms do not fit.

Two runs on the same ratings and `seed` write the same bytes, whatever order the ratings are in.

To see how good the predictions are, hold some ratings back in SQL, pass them as `pairs`, and compare `predicted_rating` with the truth in a later step. Compare it with the mean rating too: a model that does not beat that has learnt nothing useful.

`knn` works out each prediction one at a time, so it is much slower than `svd` and `nmf` on a large table, and it holds a similarity for every pair of items in memory.

This operator runs Python under `uv` because none of arc's vetted DuckDB extensions does collaborative filtering, and no Rust crate in wide use does.

<!-- arc:reference:start -->
<!-- arc:reference:end -->
