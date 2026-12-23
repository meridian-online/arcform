#include <mlpack.hpp>
using namespace mlpack;
static arma::Row<size_t> L(const size_t* y, size_t n) { return arma::Row<size_t>(y, n); }
static void put(const arma::mat& p, double* out) { std::copy(p.begin(), p.end(), out); }  // column per row of data
template <class F> static int guard(F f, char* err) { try { f(); return 0; } catch (const std::exception& e) { snprintf(err, 256, "%s", e.what()); return 1; } }
extern "C" {
// x is column-major with a column per row of the table.
int mp_softmax(const double* x, size_t d, size_t n, const size_t* y, size_t k, double lambda, const double* xt, size_t nt, double* prob, const char* save, char* err) {
  return guard([&] {
    arma::mat X(x, d, n), T(xt, d, nt), P;
    ens::L_BFGS opt; opt.MaxIterations() = 5000;
    SoftmaxRegression<> m(X, L(y, n), k, opt, lambda, true);
    arma::Row<size_t> lab;
    if (save) { { std::ofstream o(save); cereal::JSONOutputArchive a(o); a(cereal::make_nvp("m", m)); }
      SoftmaxRegression<> r; { std::ifstream i(save); cereal::JSONInputArchive a(i); a(cereal::make_nvp("m", r)); }
      arma::mat Q; m.Classify(T, lab, P); r.Classify(T, lab, Q); if (!arma::approx_equal(P, Q, "absdiff", 0)) throw std::runtime_error("reloaded model differs"); }
    m.Classify(T, lab, P); put(P, prob); }, err);
}
// mode 0: mlpack's default (L-BFGS). 1: L-BFGS from a small random start, many iterations. 2: Adam. Writes scores, and the training objective.
int mp_svm(const double* x, size_t d, size_t n, const size_t* y, size_t k, double lambda, int mode, size_t seed, const double* xt, size_t nt, double* score, double* objective, char* err) {
  return guard([&] {
    RandomSeed(seed);
    arma::mat X(x, d, n), T(xt, d, nt), S; auto lab = L(y, n);
    LinearSVM<> m(d, k, lambda, 1.0, true);
    if (mode == 0) m.Train(X, lab, k, lambda, 1.0, true);
    else if (mode == 1) { ens::L_BFGS o; o.MaxIterations() = 20000; o.MinGradientNorm() = 1e-10; o.Factr() = 1e-14; o.NumBasis() = 30; m.Train(X, lab, k, o, lambda, 1.0, true); }
    else { ens::Adam o(0.01, 32, 0.9, 0.999, 1e-8, 60 * n, -1); m.Train(X, lab, k, o, lambda, 1.0, true); }
    LinearSVMFunction<> f(X, lab, k, lambda, 1.0, true); *objective = f.Evaluate(m.Parameters());
    arma::Row<size_t> pr; m.Classify(T, pr, S); put(S, score); }, err);
}
int mp_kmeans(const double* x, size_t d, size_t n, size_t k, size_t seed, size_t* assign, double* centroids, char* err) {
  return guard([&] { RandomSeed(seed); arma::mat X(x, d, n), C; arma::Row<size_t> a; KMeans<> km; km.Cluster(X, k, a, C);
    std::copy(a.begin(), a.end(), assign); put(C, centroids); }, err);
}
int mp_gmm(const double* x, size_t d, size_t n, size_t k, size_t seed, double* prob, double* loglik, char* err) {
  return guard([&] { RandomSeed(seed); arma::mat X(x, d, n); GMM g(k, d); *loglik = g.Train(X, 5);
    for (size_t i = 0; i < n; i++) { double s = 0; for (size_t j = 0; j < k; j++) s += prob[i * k + j] = g.Probability(X.col(i), j);
      for (size_t j = 0; j < k; j++) prob[i * k + j] /= s; } }, err);
}
}
