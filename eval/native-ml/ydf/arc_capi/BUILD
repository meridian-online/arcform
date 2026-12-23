load("@rules_cc//cc:cc_library.bzl", "cc_library")
load("@rules_cc//cc:cc_static_library.bzl", "cc_static_library")
Y = "//yggdrasil_decision_forests/"
cc_library(
    name = "capi",
    srcs = ["ydf_capi.cc", "re2_escape.h"],
    hdrs = ["ydf_capi.h"],
    includes = ["."],
    alwayslink = 1,
    deps = [
        Y + "learner:abstract_learner", Y + "learner:learner_library", Y + "learner/cart",
        Y + "learner/gradient_boosted_trees", Y + "learner/random_forest",
        Y + "model:model_library", Y + "model:abstract_model", Y + "serving:example_set", Y + "serving:fast_engine",
        Y + "dataset:data_spec", Y + "dataset:types", Y + "dataset:vertical_dataset", Y + "utils:logging",
        "@com_google_absl//absl/log:globals", "@com_google_absl//absl/strings",
        "@com_google_absl//absl/container:flat_hash_map",
    ],
)
cc_static_library(name = "ydf_static", deps = [":capi"])
