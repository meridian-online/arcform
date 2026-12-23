# recommend

Recommends items to users from the ratings they have already given. `op: recommend@1` reads a Parquet file of user, item and rating rows, learns from it with [Surprise](https://surpriselib.com), and writes the items each user has not rated that the model expects them to rate highest. With `predictions` it also writes a predicted rating for each row of a table of `pairs`, or, without `pairs`, for every user and item that have no rating together.

The ratings are what people said on a scale, such as one to five stars. Clicks, views or purchases with no score are a different problem, which these algorithms do not fit.

Two runs on the same ratings and `seed` write the same bytes, whatever order the ratings are in.

To see how good the predictions are, hold some ratings back in SQL, pass them as `pairs`, and compare `predicted_rating` with the truth in a later step. Compare it with the mean rating too: a model that does not beat that has learnt nothing useful.

`knn` works out each prediction one at a time, so it is much slower than `svd` and `nmf` on a large table, and it holds a similarity for every pair of items in memory.

This operator runs Python under `uv` because none of arc's vetted DuckDB extensions does collaborative filtering, and no Rust crate in wide use does.

<!-- arc:reference:start -->

## Reference

<!-- Generated from arc's operator catalogue (src/operator.rs). Edit it there, then run `ARC_UPDATE_READMES=1 cargo test --lib operator::reference`. -->

Learns from users' ratings of items in a Parquet file with Surprise and writes the top items for each user, and predicted ratings when asked.

### What it wraps

- [Surprise](https://surpriselib.com): Fits the matrix factorisation or nearest-neighbour model and predicts ratings.
- [Apache Arrow (pyarrow)](https://arrow.apache.org/docs/python/): Reads the Parquet inputs and writes the recommendations.

### Reads

| Key | Names | Required | Description |
|---|---|---|---|
| `ratings` | file | yes | The Parquet file of known ratings. |
| `user` | column of `ratings` | yes | The column that names the user. |
| `item` | column of `ratings` | yes | The column that names the item. |
| `rating` | column of `ratings` | yes | The numeric column holding the rating. |
| `pairs` | file | no | The users and items to predict ratings for; every unrated pair when unset. |

### Writes

| Key | Names | Required | Description |
|---|---|---|---|
| `out` | file | yes | The Parquet file of the top items for each user. |
| `predictions` | file | no | The Parquet file of predicted ratings. |

### Parameters

| Key | Type | Required | Default | Description |
|---|---|---|---|---|
| `algorithm` | one of `knn`, `nmf`, `svd` | no | `svd` | How to learn from the ratings. `svd`: matrix factorisation with a bias for each user and item. `nmf`: matrix factorisation with factors that are never negative, which refuses a negative rating. `knn`: a weighted average of the user's ratings of the most similar items, the slowest of the three on a large table. |
| `epochs` | integer | no | none | How many passes training makes over the ratings. Unset, Surprise's default (20 for `svd`, 50 for `nmf`). Refused with `knn`. |
| `factors` | integer | no | none | How many factors describe each user and item. Unset, Surprise's default (100 for `svd`, 15 for `nmf`). Refused with `knn`. |
| `neighbours` | integer | no | none | The most similar items a prediction averages over. Unset, 40. Refused with `svd` and `nmf`. |
| `seed` | integer | no | `123456` | The random seed the factors start from. The same seed and ratings write the same bytes, whatever order the ratings are in. `knn` draws nothing at random, so the seed does not change it. |
| `top_n` | integer | no | `10` | How many items to recommend to each user. A user with fewer unrated items gets those. |

### Example step

```yaml
- name: recommend_films
  op: recommend@1
  with:
    ratings: build/film_ratings.parquet
    user: viewer
    item: film
    rating: stars
    top_n: 5
    out: build/films_to_watch.parquet
```

<!-- arc:reference:end -->
