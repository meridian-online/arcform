#include "arc_capi/ydf_capi.h"

#include <algorithm>
#include <cmath>
#include <cstring>
#include <memory>
#include <string>
#include <string_view>
#include <vector>

#include "absl/container/flat_hash_map.h"
#include "absl/log/globals.h"
#include "absl/status/status.h"
#include "absl/strings/str_cat.h"
#include "absl/strings/string_view.h"
#include "re2_escape.h"
#include "yggdrasil_decision_forests/dataset/data_spec.h"
#include "yggdrasil_decision_forests/dataset/data_spec.pb.h"
#include "yggdrasil_decision_forests/dataset/types.h"
#include "yggdrasil_decision_forests/dataset/vertical_dataset.h"
#include "yggdrasil_decision_forests/learner/abstract_learner.h"
#include "yggdrasil_decision_forests/learner/learner_library.h"
#include "yggdrasil_decision_forests/model/abstract_model.h"
#include "yggdrasil_decision_forests/model/model_library.h"
#include "yggdrasil_decision_forests/serving/example_set.h"
#include "yggdrasil_decision_forests/serving/fast_engine.h"
#include "yggdrasil_decision_forests/utils/logging.h"

namespace ydf = yggdrasil_decision_forests;
using ydf::dataset::VerticalDataset;
namespace spec = ydf::dataset::proto;

struct ydf_data {
  VerticalDataset ds;
  bool fixed_spec = false;
};
struct ydf_model {
  std::unique_ptr<ydf::model::AbstractModel> m;
  std::shared_ptr<const ydf::serving::FastEngine> engine;
};

namespace {
int Fail(const absl::Status& s, char* err, size_t len) {
  if (err && len) {
    std::string t(s.message());
    size_t k = std::min(len - 1, t.size());
    memcpy(err, t.data(), k);
    err[k] = 0;
  }
  return 1;
}

// The column to fill: the model's own when scoring, a new one built from `spec` when training.
absl::Status Column(ydf_data* d, const char* name, const spec::Column& want, int* idx) {
  if (d->fixed_spec) {
    *idx = ydf::dataset::GetOptionalColumnIdxFromName(name, d->ds.data_spec()).value_or(-1);
    if (*idx < 0) return absl::InvalidArgumentError(absl::StrCat("the model has no column ", name));
    if (d->ds.data_spec().columns(*idx).type() != want.type())
      return absl::InvalidArgumentError(absl::StrCat("column ", name, " changed type"));
    return absl::OkStatus();
  }
  auto c = d->ds.AddColumn(want);
  if (!c.ok()) return c.status();
  *idx = d->ds.ncol() - 1;
  return absl::OkStatus();
}

void Rows(ydf_data* d, size_t n) {
  d->ds.set_nrow(n);
  if (!d->fixed_spec) d->ds.mutable_data_spec()->set_created_num_rows(n);
}

absl::StatusOr<std::shared_ptr<const ydf::serving::FastEngine>> Engine(ydf::model::AbstractModel* m) {
  if (auto s = m->Validate(); !s.ok()) return s;
  auto e = m->BuildFastEngine();
  if (!e.ok()) return e.status();
  return std::shared_ptr<const ydf::serving::FastEngine>(std::move(*e));
}
}  // namespace

extern "C" {

ydf_data* ydf_data_new(void) {
  absl::SetMinLogLevel(absl::LogSeverityAtLeast::kError);
  ydf::logging::SetLoggingLevel(0);
  return new ydf_data();
}

ydf_data* ydf_data_for_model(const ydf_model* m) {
  auto* d = ydf_data_new();
  d->ds.set_data_spec(m->m->data_spec());
  if (!d->ds.CreateColumnsFromDataspec().ok()) { delete d; return nullptr; }
  d->fixed_spec = true;
  return d;
}

void ydf_data_free(ydf_data* d) { delete d; }

int ydf_add_number(ydf_data* d, const char* name, const float* v, size_t n, char* err, size_t len) {
  spec::Column c;
  c.set_name(name);
  c.set_type(spec::ColumnType::NUMERICAL);
  size_t valid = 0;
  double sum = 0, sq = 0, lo = 0, hi = 0;
  for (size_t i = 0; i < n; i++) {
    const float x = v[i];
    if (std::isnan(x)) continue;
    if (std::isinf(x)) return Fail(absl::InvalidArgumentError(absl::StrCat("infinite value in ", name)), err, len);
    sum += x;
    sq += x * x;  // float product, as YDF's Python package does
    if (!valid || x < lo) lo = x;
    if (!valid || x > hi) hi = x;
    valid++;
  }
  c.set_count_nas(n - valid);
  auto* num = c.mutable_numerical();
  if (valid) {
    const double mean = sum / valid;
    num->set_min_value(lo);
    num->set_max_value(hi);
    num->set_mean(mean);
    num->set_standard_deviation(std::sqrt(sq / valid - mean * mean));
  }
  int idx;
  if (auto s = Column(d, name, c, &idx); !s.ok()) return Fail(s, err, len);
  auto col = d->ds.MutableColumnWithCastWithStatus<VerticalDataset::NumericalColumn>(idx);
  if (!col.ok()) return Fail(col.status(), err, len);
  (*col)->mutable_values()->assign(v, v + n);
  Rows(d, n);
  return 0;
}

int ydf_add_bool(ydf_data* d, const char* name, const uint8_t* v, size_t n, char* err, size_t len) {
  spec::Column c;
  c.set_name(name);
  c.set_type(spec::ColumnType::BOOLEAN);
  size_t t = 0;
  for (size_t i = 0; i < n; i++) t += v[i] != 0;
  c.set_count_nas(0);
  c.mutable_boolean()->set_count_true(t);
  c.mutable_boolean()->set_count_false(n - t);
  int idx;
  if (auto s = Column(d, name, c, &idx); !s.ok()) return Fail(s, err, len);
  auto col = d->ds.MutableColumnWithCastWithStatus<VerticalDataset::BooleanColumn>(idx);
  if (!col.ok()) return Fail(col.status(), err, len);
  auto& out = *(*col)->mutable_values();
  out.resize(n);
  for (size_t i = 0; i < n; i++) out[i] = v[i] != 0;
  Rows(d, n);
  return 0;
}

int ydf_add_text(ydf_data* d, const char* name, const char* const* v, size_t n,
                 const char* const* classes, size_t n_classes, char* err, size_t len) {
  absl::flat_hash_map<absl::string_view, size_t> count;
  size_t valid = 0, oov = 0;
  for (size_t i = 0; i < n; i++)
    if (*v[i]) { count[v[i]]++; valid++; }
  std::vector<std::pair<std::string, size_t>> items;
  if (classes) {
    size_t known = 0;
    for (size_t i = 0; i < n_classes; i++) {
      auto it = count.find(classes[i]);
      const size_t k = it == count.end() ? 0 : it->second;
      known += k;
      items.push_back({classes[i], k});
    }
    oov = 0;
    if (known != valid && !d->fixed_spec)
      return Fail(absl::InvalidArgumentError("a label value is not in classes"), err, len);
  } else {
    // YDF's defaults: a value seen fewer than 5 times is "out of dictionary"; at most 2,000 values.
    for (auto& kv : count) {
      if (kv.second < 5) { oov += kv.second; continue; }
      items.push_back({std::string(kv.first), kv.second});
    }
    std::sort(items.begin(), items.end(), [](const auto& a, const auto& b) {
      return a.second != b.second ? a.second > b.second : a.first < b.first; });
    for (size_t i = 2000; i < items.size(); i++) oov += items[i].second;
    if (items.size() > 2000) items.resize(2000);
  }
  items.insert(items.begin(), {ydf::dataset::kOutOfDictionaryItemKey, oov});
  spec::Column c;
  c.set_name(name);
  c.set_type(spec::ColumnType::CATEGORICAL);
  c.set_count_nas(n - valid);
  auto* cat = c.mutable_categorical();
  for (size_t i = 0; i < items.size(); i++) {
    auto& it = (*cat->mutable_items())[items[i].first];
    it.set_count(items[i].second);
    it.set_index(i);
  }
  cat->set_number_of_unique_values(items.size());
  int idx;
  if (auto s = Column(d, name, c, &idx); !s.ok()) return Fail(s, err, len);
  auto col = d->ds.MutableColumnWithCastWithStatus<VerticalDataset::CategoricalColumn>(idx);
  if (!col.ok()) return Fail(col.status(), err, len);
  const auto& dict = d->ds.data_spec().columns(idx).categorical().items();
  (*col)->Resize(n);
  auto& out = *(*col)->mutable_values();
  for (size_t i = 0; i < n; i++) {
    if (!*v[i]) { out[i] = VerticalDataset::CategoricalColumn::kNaValue; continue; }
    const auto it = dict.find(v[i]);
    out[i] = it == dict.end() ? ydf::dataset::kOutOfDictionaryItemIndex : it->second.index();
  }
  Rows(d, n);
  return 0;
}

ydf_model* ydf_train(ydf_data* d, const char* label, int regression, const char* learner,
                     int num_trees, int64_t seed, char* err, size_t len) {
  ydf::model::proto::TrainingConfig cfg;
  cfg.set_learner(learner);
  cfg.set_label(absl::StrCat("^", EscapeRegex(label), "$"));
  cfg.set_task(regression ? ydf::model::proto::Task::REGRESSION : ydf::model::proto::Task::CLASSIFICATION);
  cfg.mutable_metadata()->set_framework("arc");
  ydf::model::proto::DeploymentConfig dep;
  dep.set_num_threads(1);
  std::unique_ptr<ydf::model::AbstractLearner> l;
  if (auto s = ydf::model::GetLearner(cfg, &l, dep); !s.ok()) { Fail(s, err, len); return nullptr; }
  ydf::model::proto::GenericHyperParameters hp;
  auto* f = hp.add_fields();
  f->set_name("random_seed");
  f->mutable_value()->set_integer(seed);
  if (num_trees > 0) {
    f = hp.add_fields();
    f->set_name("num_trees");
    f->mutable_value()->set_integer(num_trees);
  }
  if (auto s = l->SetHyperParameters(hp); !s.ok()) { Fail(s, err, len); return nullptr; }
  // Columns the caller did not fill would be short; YDF's own resize fills them with missing.
  auto m = l->TrainWithStatus(d->ds);
  if (!m.ok()) { Fail(m.status(), err, len); return nullptr; }
  auto e = Engine(m->get());
  if (!e.ok()) { Fail(e.status(), err, len); return nullptr; }
  return new ydf_model{std::move(*m), std::move(*e)};
}

int ydf_save(const ydf_model* m, const char* dir, char* err, size_t len) {
  auto s = ydf::model::SaveModel(dir, *m->m);
  return s.ok() ? 0 : Fail(s, err, len);
}

ydf_model* ydf_load(const char* dir, char* err, size_t len) {
  absl::SetMinLogLevel(absl::LogSeverityAtLeast::kError);
  ydf::logging::SetLoggingLevel(0);
  std::unique_ptr<ydf::model::AbstractModel> m;
  if (auto s = ydf::model::LoadModel(dir, &m); !s.ok()) { Fail(s, err, len); return nullptr; }
  auto e = Engine(m.get());
  if (!e.ok()) { Fail(e.status(), err, len); return nullptr; }
  return new ydf_model{std::move(m), std::move(*e)};
}

void ydf_model_free(ydf_model* m) { delete m; }

int ydf_outputs(const ydf_model* m) { return m->engine->NumPredictionDimension(); }

int ydf_predict(const ydf_model* m, ydf_data* d, float* out, size_t out_len, char* err, size_t len) {
  const auto& e = *m->engine;
  const size_t n = d->ds.nrow(), k = e.NumPredictionDimension();
  if (out_len != n * k) return Fail(absl::InvalidArgumentError("out has the wrong length"), err, len);
  d->ds.Resize(n);  // a column not given (the label) becomes missing
  const size_t block = 1000;
  auto ex = e.AllocateExamples(block);
  std::vector<float> p;
  for (size_t b = 0; b < n; b += block) {
    const size_t end = std::min(n, b + block);
    if (auto s = ydf::serving::CopyVerticalDatasetToAbstractExampleSet(d->ds, b, end, e.features(), ex.get()); !s.ok())
      return Fail(s, err, len);
    e.Predict(*ex, end - b, &p);
    memcpy(out + b * k, p.data(), (end - b) * k * sizeof(float));
  }
  return 0;
}
}
