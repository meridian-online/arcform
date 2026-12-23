// A small C interface over YDF's C++ training and serving calls.
#pragma once
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif
typedef struct ydf_data ydf_data;
typedef struct ydf_model ydf_model;
// Every call that can fail returns NULL or non-zero and writes a message to err.
ydf_data* ydf_data_new(void);
// Data laid out as `model` expects, for scoring.
ydf_data* ydf_data_for_model(const ydf_model*);
void ydf_data_free(ydf_data*);
int ydf_add_number(ydf_data*, const char* name, const float* v, size_t n, char* err, size_t err_len);
int ydf_add_bool(ydf_data*, const char* name, const uint8_t* v, size_t n, char* err, size_t err_len);
// An empty string is a missing value. `classes` fixes a label's class order; NULL for a feature.
int ydf_add_text(ydf_data*, const char* name, const char* const* v, size_t n,
                 const char* const* classes, size_t n_classes, char* err, size_t err_len);
// learner: CART, GRADIENT_BOOSTED_TREES, RANDOM_FOREST. num_trees 0 keeps YDF's default.
ydf_model* ydf_train(ydf_data*, const char* label, int regression, const char* learner,
                     int num_trees, int64_t seed, char* err, size_t err_len);
int ydf_save(const ydf_model*, const char* dir, char* err, size_t err_len);
ydf_model* ydf_load(const char* dir, char* err, size_t err_len);
void ydf_model_free(ydf_model*);
// 1 for regression and binary classification, else one per class.
int ydf_outputs(const ydf_model*);
int ydf_predict(const ydf_model*, ydf_data*, float* out, size_t out_len, char* err, size_t err_len);
#ifdef __cplusplus
}
#endif
