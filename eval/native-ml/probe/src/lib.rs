#![allow(dead_code, unused)]
use std::{collections::BTreeMap, ffi::*, fs, time::Instant};
pub enum Col { Num(Vec<f64>), Text(Vec<String>), Bool(Vec<bool>) }
pub struct Table { pub names: Vec<String>, pub cols: Vec<Col>, pub fold: Vec<usize>, pub n: usize }
impl Table {
    fn read(p: &str) -> Table {
        let mut r = csv::Reader::from_path(p).unwrap();
        let h: Vec<(String, String)> = r.headers().unwrap().iter().map(|s| { let (a, b) = s.rsplit_once(':').unwrap(); (a.into(), b.into()) }).collect();
        let mut raw = vec![vec![]; h.len()];
        for rec in r.records() { for (i, v) in rec.unwrap().iter().enumerate() { raw[i].push(v.to_string()); } }
        let n = raw[0].len();
        let (mut names, mut cols, mut fold) = (vec![], vec![], vec![]);
        for ((name, t), v) in h.into_iter().zip(raw) {
            if name == "fold" { fold = v.iter().map(|s| s.parse().unwrap()).collect(); continue; }
            names.push(name);
            cols.push(match t.as_str() {
                "n" => Col::Num(v.iter().map(|s| if s.is_empty() { f64::NAN } else { s.parse().unwrap() }).collect()),
                "b" => Col::Bool(v.iter().map(|s| s == "True").collect()),
                _ => Col::Text(v),
            });
        }
        Table { names, cols, fold, n }
    }
    fn regression(&self) -> bool { matches!(self.cols.last().unwrap(), Col::Num(_)) }
    fn classes(&self) -> Vec<String> {
        match self.cols.last().unwrap() { Col::Text(v) => { let mut c = v.clone(); c.sort(); c.dedup(); c } _ => vec![] }
    }
    fn rows(&self, f: impl Fn(usize) -> bool) -> Vec<usize> { (0..self.n).filter(|&i| f(i)).collect() }
    /// Row-major numbers; text as the position of the value in its sorted distinct values.
    fn matrix(&self, rows: &[usize]) -> (Vec<f64>, usize) {
        let d = self.cols.len() - 1;
        let codes: Vec<BTreeMap<&str, f64>> = self.cols[..d].iter().map(|c| match c {
            Col::Text(v) => { let mut u: Vec<&str> = v.iter().map(|s| s.as_str()).filter(|s| !s.is_empty()).collect(); u.sort(); u.dedup(); u.into_iter().enumerate().map(|(i, s)| (s, i as f64)).collect() }
            _ => BTreeMap::new() }).collect();
        let mut m = Vec::with_capacity(rows.len() * d);
        for &r in rows { for (j, c) in self.cols[..d].iter().enumerate() { m.push(match c {
            Col::Num(v) => v[r], Col::Bool(v) => v[r] as u8 as f64, Col::Text(v) => codes[j].get(v[r].as_str()).copied().unwrap_or(f64::NAN) }); } }
        (m, d)
    }
    fn label_codes(&self, rows: &[usize]) -> Vec<usize> {
        let c = self.classes(); let Col::Text(v) = self.cols.last().unwrap() else { panic!() };
        rows.iter().map(|&r| c.binary_search(&v[r]).unwrap()).collect()
    }
}
/// Out-of-fold predictions: k numbers for each row.
fn cv(t: &Table, k: usize, mut f: impl FnMut(&[usize], &[usize], usize) -> Vec<f64>) -> Vec<f64> {
    let mut out = vec![0.0; t.n * k];
    for fold in 0..5 {
        let (tr, te) = (t.rows(|i| t.fold[i] != fold), t.rows(|i| t.fold[i] == fold));
        let p = f(&tr, &te, fold);
        assert_eq!(p.len(), te.len() * k);
        for (a, &r) in te.iter().enumerate() { out[r * k..][..k].copy_from_slice(&p[a * k..][..k]); }
    }
    out
}
fn write(path: &str, v: &[f64], k: usize) {
    let s: String = v.chunks(k).map(|r| r.iter().map(|x| format!("{x:?}")).collect::<Vec<_>>().join(",") + "\n").collect();
    fs::write(path, s).unwrap();
}
const E: usize = 1024;
fn lam() -> f64 { std::env::var("LAMBDA").map(|s| s.parse().unwrap()).unwrap_or(1e-4) }
fn msg(e: &[u8]) -> String { String::from_utf8_lossy(&e[..e.iter().position(|&b| b == 0).unwrap_or(0)]).into() }
fn cs(s: &str) -> CString { CString::new(s).unwrap() }

#[cfg(feature = "ydf")]
pub mod y {
    use super::*;
    #[repr(C)] pub struct D { _p: [u8; 0] }
    #[repr(C)] pub struct M { _p: [u8; 0] }
    type C = *const c_char; type Er = *mut u8;
    unsafe extern "C" {
        fn ydf_data_new() -> *mut D; fn ydf_data_for_model(m: *const M) -> *mut D; fn ydf_data_free(d: *mut D);
        fn ydf_add_number(d: *mut D, n: C, v: *const f32, k: usize, e: Er, l: usize) -> c_int;
        fn ydf_add_bool(d: *mut D, n: C, v: *const u8, k: usize, e: Er, l: usize) -> c_int;
        fn ydf_add_text(d: *mut D, n: C, v: *const C, k: usize, cl: *const C, nc: usize, e: Er, l: usize) -> c_int;
        fn ydf_train(d: *mut D, label: C, reg: c_int, learner: C, trees: c_int, seed: i64, e: Er, l: usize) -> *mut M;
        fn ydf_save(m: *const M, dir: C, e: Er, l: usize) -> c_int; fn ydf_load(dir: C, e: Er, l: usize) -> *mut M;
        fn ydf_model_free(m: *mut M); fn ydf_outputs(m: *const M) -> c_int;
        fn ydf_predict(m: *const M, d: *mut D, o: *mut f32, n: usize, e: Er, l: usize) -> c_int;
    }
    unsafe fn fill(d: *mut D, t: &Table, rows: &[usize], label: bool) { unsafe {
        let mut e = [0u8; E]; let last = t.cols.len() - 1;
        let classes: Vec<CString> = t.classes().iter().map(|s| cs(s)).collect(); let cp: Vec<C> = classes.iter().map(|c| c.as_ptr()).collect();
        // The label goes first, as the Python package lays it out.
        let order = std::iter::once(last).filter(|_| label).chain(0..last);
        for i in order { let n = cs(&t.names[i]);
            let rc = match &t.cols[i] {
                Col::Num(v) => { let v: Vec<f32> = rows.iter().map(|&r| v[r] as f32).collect(); ydf_add_number(d, n.as_ptr(), v.as_ptr(), v.len(), e.as_mut_ptr(), E) }
                Col::Bool(v) => { let v: Vec<u8> = rows.iter().map(|&r| v[r] as u8).collect(); ydf_add_bool(d, n.as_ptr(), v.as_ptr(), v.len(), e.as_mut_ptr(), E) }
                Col::Text(v) => { let v: Vec<CString> = rows.iter().map(|&r| cs(&v[r])).collect(); let p: Vec<C> = v.iter().map(|c| c.as_ptr()).collect();
                    let l = i == last; ydf_add_text(d, n.as_ptr(), p.as_ptr(), p.len(), if l { cp.as_ptr() } else { std::ptr::null() }, if l { cp.len() } else { 0 }, e.as_mut_ptr(), E) }
            }; assert_eq!(rc, 0, "{}", msg(&e)); }
    } }
    unsafe fn apply(m: *mut M, t: &Table, rows: &[usize]) -> Vec<f32> { unsafe {
        let mut e = [0u8; E]; let d = ydf_data_for_model(m); fill(d, t, rows, false); let k = ydf_outputs(m) as usize;
        let mut o = vec![0f32; rows.len() * k]; assert_eq!(ydf_predict(m, d, o.as_mut_ptr(), o.len(), e.as_mut_ptr(), E), 0, "{}", msg(&e)); ydf_data_free(d); o } }
    fn widen(t: &Table, p: Vec<f32>) -> Vec<f64> { if t.classes().len() == 2 { p.into_iter().flat_map(|p| [1.0 - p as f64, p as f64]).collect() } else { p.into_iter().map(|p| p as f64).collect() } }
    pub fn run(t: &Table, learner: &str, seed: i64, dir: &str) -> Vec<f64> {
        cv(t, t.classes().len().max(1), |tr, te, fold| unsafe {
            let mut e = [0u8; E]; let d = ydf_data_new(); fill(d, t, tr, true);
            let m = ydf_train(d, cs(t.names.last().unwrap()).as_ptr(), t.regression() as c_int, cs(learner).as_ptr(), 0, seed, e.as_mut_ptr(), E);
            assert!(!m.is_null(), "{}", msg(&e)); ydf_data_free(d);
            let p = apply(m, t, te);
            if fold == 0 { let s = cs(dir); assert_eq!(ydf_save(m, s.as_ptr(), e.as_mut_ptr(), E), 0, "{}", msg(&e)); let r = ydf_load(s.as_ptr(), e.as_mut_ptr(), E); assert!(!r.is_null(), "{}", msg(&e));
                assert_eq!(apply(r, t, te), p, "a reloaded model predicts differently"); ydf_model_free(r); }
            ydf_model_free(m); widen(t, p) })
    }
    /// Score fold 0 with a model saved by anyone, including the Python package.
    pub fn score(t: &Table, dir: &str) -> Vec<f64> { unsafe { let mut e = [0u8; E]; let m = ydf_load(cs(dir).as_ptr(), e.as_mut_ptr(), E); assert!(!m.is_null(), "{}", msg(&e)); widen(t, apply(m, t, &t.rows(|i| t.fold[i] == 0))) } }
}
#[cfg(feature = "lightgbm")]
pub mod l {
    use super::*; use lightgbm3_sys::*;
    fn ok(rc: c_int) { if rc != 0 { panic!("{}", unsafe { CStr::from_ptr(LGBM_GetLastError()) }.to_string_lossy()) } }
    pub fn run(t: &Table, seed: i64, dir: &str) -> Vec<f64> {
        let k = t.classes().len().max(1);
        let cat: Vec<String> = t.cols[..t.cols.len() - 1].iter().enumerate().filter(|(_, c)| matches!(c, Col::Text(_))).map(|(i, _)| i.to_string()).collect();
        let obj = match k { 1 => "objective=regression".into(), 2 => "objective=binary".into(), _ => format!("objective=multiclass num_class={k}") };
        let p = cs(&format!("{obj} seed={seed} num_threads=1 deterministic=true force_row_wise=true bagging_fraction=0.8 bagging_freq=1 feature_fraction=0.8 verbosity=-1 categorical_feature={}", cat.join(",")));
        cv(t, k, |tr, te, fold| unsafe {
            let (x, d) = t.matrix(tr); let y: Vec<f32> = if k == 1 { let Col::Num(v) = t.cols.last().unwrap() else { panic!() }; tr.iter().map(|&r| v[r] as f32).collect() } else { t.label_codes(tr).iter().map(|&v| v as f32).collect() };
            let mut ds = std::ptr::null_mut(); ok(LGBM_DatasetCreateFromMat(x.as_ptr().cast(), C_API_DTYPE_FLOAT64 as i32, tr.len() as i32, d as i32, 1, p.as_ptr(), std::ptr::null_mut(), &mut ds));
            ok(LGBM_DatasetSetField(ds, c"label".as_ptr(), y.as_ptr().cast(), y.len() as i32, C_API_DTYPE_FLOAT32 as i32));
            let mut b = std::ptr::null_mut(); ok(LGBM_BoosterCreate(ds, p.as_ptr(), &mut b)); let mut fin = 0;
            for _ in 0..100 { ok(LGBM_BoosterUpdateOneIter(b, &mut fin)); if fin != 0 { break; } }
            let (q, _) = t.matrix(te); let ko = if k == 2 { 1 } else { k };
            let pred = |b| { let mut o = vec![0f64; te.len() * ko]; let mut n = 0; ok(LGBM_BoosterPredictForMat(b, q.as_ptr().cast(), C_API_DTYPE_FLOAT64 as i32, te.len() as i32, d as i32, 1, C_API_PREDICT_NORMAL as i32, 0, -1, c"num_threads=1".as_ptr(), &mut n, o.as_mut_ptr())); o };
            let o = pred(b);
            if fold == 0 { let f = cs(&format!("{dir}.txt")); ok(LGBM_BoosterSaveModel(b, 0, -1, 0, f.as_ptr())); let (mut it, mut r) = (0, std::ptr::null_mut()); ok(LGBM_BoosterCreateFromModelfile(f.as_ptr(), &mut it, &mut r)); assert_eq!(pred(r), o, "a reloaded model predicts differently"); LGBM_BoosterFree(r); }
            LGBM_BoosterFree(b); LGBM_DatasetFree(ds);
            if k == 2 { o.into_iter().flat_map(|p| [1.0 - p, p]).collect() } else { o } })
    }
}
#[cfg(feature = "mlpack")]
pub mod m {
    use super::*;
    unsafe extern "C" {
        fn mp_softmax(x: *const f64, d: usize, n: usize, y: *const usize, k: usize, l: f64, xt: *const f64, nt: usize, p: *mut f64, save: *const c_char, e: *mut u8) -> c_int;
        fn mp_svm(x: *const f64, d: usize, n: usize, y: *const usize, k: usize, l: f64, mode: c_int, seed: usize, xt: *const f64, nt: usize, s: *mut f64, obj: *mut f64, e: *mut u8) -> c_int;
        fn mp_kmeans(x: *const f64, d: usize, n: usize, k: usize, seed: usize, a: *mut usize, c: *mut f64, e: *mut u8) -> c_int;
        fn mp_gmm(x: *const f64, d: usize, n: usize, k: usize, seed: usize, p: *mut f64, ll: *mut f64, e: *mut u8) -> c_int;
    }
    pub fn softmax(t: &Table, dir: &str) -> Vec<f64> { let k = t.classes().len(); cv(t, k, |tr, te, fold| unsafe {
        let ((x, d), (q, _), y) = (t.matrix(tr), t.matrix(te), t.label_codes(tr)); let mut o = vec![0.; te.len() * k]; let mut e = [0u8; E]; let s = cs(&format!("{dir}.json"));
        assert_eq!(mp_softmax(x.as_ptr(), d, tr.len(), y.as_ptr(), k, lam(), q.as_ptr(), te.len(), o.as_mut_ptr(), if fold == 0 { s.as_ptr() } else { std::ptr::null() }, e.as_mut_ptr()), 0, "{}", msg(&e)); o }) }
    pub fn svm(t: &Table, mode: i32, seed: usize) -> Vec<f64> { let k = t.classes().len(); cv(t, k, |tr, te, fold| unsafe {
        let ((x, d), (q, _), y) = (t.matrix(tr), t.matrix(te), t.label_codes(tr)); let mut o = vec![0.; te.len() * k]; let mut e = [0u8; E]; let mut obj = 0.;
        assert_eq!(mp_svm(x.as_ptr(), d, tr.len(), y.as_ptr(), k, lam(), mode, seed, q.as_ptr(), te.len(), o.as_mut_ptr(), &mut obj, e.as_mut_ptr()), 0, "{}", msg(&e));
        if fold == 0 { eprintln!("svm mode {mode}: training objective {obj:.6}"); } o }) }
    pub fn kmeans(t: &Table, seed: usize) -> Vec<f64> { unsafe { let r: Vec<usize> = (0..t.n).collect(); let (x, d) = t.matrix(&r); let (mut a, mut c, mut e) = (vec![0; t.n], vec![0.; 4 * d], [0u8; E]);
        assert_eq!(mp_kmeans(x.as_ptr(), d, t.n, 4, seed, a.as_mut_ptr(), c.as_mut_ptr(), e.as_mut_ptr()), 0, "{}", msg(&e)); a.into_iter().map(|v| v as f64).collect() } }
    pub fn gmm(t: &Table, seed: usize) -> Vec<f64> { unsafe { let r: Vec<usize> = (0..t.n).collect(); let (x, d) = t.matrix(&r); let (mut p, mut ll, mut e) = (vec![0.; t.n * 4], 0., [0u8; E]);
        assert_eq!(mp_gmm(x.as_ptr(), d, t.n, 4, seed, p.as_mut_ptr(), &mut ll, e.as_mut_ptr()), 0, "{}", msg(&e)); eprintln!("gmm mean log-likelihood {:.6}", ll / t.n as f64); p } }
}
#[cfg(feature = "linfa")]
pub mod f {
    use super::*; use linfa::prelude::*; use ndarray::{Array1, Array2, ArrayView2}; use rand_xoshiro::{Xoshiro256Plus, rand_core::SeedableRng};
    fn a((x, d): (Vec<f64>, usize)) -> Array2<f64> { Array2::from_shape_vec((x.len() / d, d), x).unwrap() }
    pub fn softmax(t: &Table) -> Vec<f64> { let k = t.classes().len(); cv(t, k, |tr, te, _| {
        // linfa penalises the summed loss, so alpha is lambda times the rows.
        let m = linfa_logistic::MultiLogisticRegression::default().alpha(lam() * tr.len() as f64).max_iterations(5000).gradient_tolerance(1e-6).fit(&Dataset::new(a(t.matrix(tr)), Array1::from(t.label_codes(tr)))).unwrap();
        m.predict_probabilities(&a(t.matrix(te))).iter().copied().collect() }) }
    /// One machine for each class against the rest; `Pr` gives a Platt-scaled probability.
    pub fn svm(t: &Table) -> Vec<f64> { let k = t.classes().len(); cv(t, k, |tr, te, _| {
        let (x, y, q) = (a(t.matrix(tr)), t.label_codes(tr), a(t.matrix(te))); let mut o = vec![0.; te.len() * k];
        for c in 0..k { let ds = Dataset::new(x.clone(), y.iter().map(|&v| v == c).collect::<Array1<bool>>()); let c1 = 1.0 / (lam() * tr.len() as f64);
            let m = linfa_svm::Svm::<f64, linfa::dataset::Pr>::params().pos_neg_weights(c1, c1).eps(1e-3).linear_kernel().fit(&ds).unwrap();
            for (i, p) in m.predict(&q).iter().enumerate() { o[i * k + c] = **p as f64; } }
        o.chunks_mut(k).for_each(|r| { let s: f64 = r.iter().sum(); r.iter_mut().for_each(|v| *v /= s) }); o }) }
    pub fn kmeans(t: &Table, seed: u64) -> Vec<f64> { let r: Vec<usize> = (0..t.n).collect(); let ds = DatasetBase::from(a(t.matrix(&r)));
        let m = linfa_clustering::KMeans::params_with_rng(4, Xoshiro256Plus::seed_from_u64(seed)).n_runs(5).fit(&ds).unwrap(); m.predict(&ds.records).iter().map(|&v| v as f64).collect() }
    pub fn gmm(t: &Table, seed: u64) -> Vec<f64> { let r: Vec<usize> = (0..t.n).collect(); let ds = DatasetBase::from(a(t.matrix(&r)));
        linfa_clustering::GaussianMixtureModel::params_with_rng(4, Xoshiro256Plus::seed_from_u64(seed)).fit(&ds).unwrap().predict_proba(&ds.records).iter().copied().collect() }
}
#[cfg(feature = "prophet")]
pub mod p {
    use super::*; use augurs_prophet::*;
    /// Holds back the last `h` points; writes yhat, lower and upper for them.
    pub fn run(path: &str, h: usize) -> Vec<f64> {
        let mut r = csv::Reader::from_path(path).unwrap(); let (ds, y): (Vec<i64>, Vec<f64>) = r.records().map(|x| { let x = x.unwrap(); (x[0].parse::<i64>().unwrap(), x[1].parse::<f64>().unwrap()) }).unzip();
        let n = ds.len() - h; let mut m = Prophet::new(ProphetOptions::default(), NativeOptimizer::new());
        m.fit(TrainingData::new(ds[..n].to_vec(), y[..n].to_vec()).unwrap(), augurs_prophet::optimizer::OptimizeOpts { seed: Some(1), ..Default::default() }).unwrap();
        let s = serde_json::to_string(&m).unwrap(); let m2: Prophet<NativeOptimizer> = serde_json::from_str(&s).unwrap();
        let p = m.predict(PredictionData::new(ds[n..].to_vec())).unwrap(); let p2 = m2.predict(PredictionData::new(ds[n..].to_vec())).unwrap(); assert_eq!(p.yhat.point, p2.yhat.point, "a reloaded model predicts differently");
        let (l, u) = (p.yhat.lower.unwrap(), p.yhat.upper.unwrap()); (0..h).flat_map(|i| [p.yhat.point[i], l[i], u[i]]).collect()
    }
}
pub fn run() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 4 { eprintln!("probe TOOL DATA OUT [SEED]"); return; }
    let seed: u64 = a.get(4).map(|s| s.parse().unwrap()).unwrap_or(123456);
    let dir = format!("{}.model", a[3]); let start = Instant::now();
    let (tool, k): (&str, usize); 
    #[cfg(feature = "prophet")]
    if a[1] == "prophet" { let v = p::run(&a[2], a[4].parse().unwrap()); write(&a[3], &v, 3); eprintln!("prophet {} {:.2}s", a[2], start.elapsed().as_secs_f64()); return; }
    let t = Table::read(&a[2]); let mut kk = t.classes().len().max(1);
    let v: Vec<f64> = match a[1].as_str() {
        #[cfg(feature = "ydf")] "ydf-gbt" => y::run(&t, "GRADIENT_BOOSTED_TREES", seed as i64, &dir),
        #[cfg(feature = "ydf")] "ydf-rf" => y::run(&t, "RANDOM_FOREST", seed as i64, &dir),
        #[cfg(feature = "ydf")] "ydf-cart" => y::run(&t, "CART", seed as i64, &dir),
        #[cfg(feature = "ydf")] "ydf-score" => y::score(&t, &a[5]),
        #[cfg(feature = "lightgbm")] "lgbm" => l::run(&t, seed as i64, &dir),
        #[cfg(feature = "mlpack")] "softmax-mlpack" => m::softmax(&t, &dir),
        #[cfg(feature = "mlpack")] "svm-mlpack0" => m::svm(&t, 0, seed as usize),
        #[cfg(feature = "mlpack")] "svm-mlpack1" => m::svm(&t, 1, seed as usize),
        #[cfg(feature = "mlpack")] "svm-mlpack2" => m::svm(&t, 2, seed as usize),
        #[cfg(feature = "mlpack")] "kmeans-mlpack" => { kk = 1; m::kmeans(&t, seed as usize) }
        #[cfg(feature = "mlpack")] "gmm-mlpack" => m::gmm(&t, seed as usize),
        #[cfg(feature = "linfa")] "softmax-linfa" => f::softmax(&t),
        #[cfg(feature = "linfa")] "svm-linfa" => f::svm(&t),
        #[cfg(feature = "linfa")] "kmeans-linfa" => { kk = 1; f::kmeans(&t, seed) }
        #[cfg(feature = "linfa")] "gmm-linfa" => f::gmm(&t, seed),
        x => panic!("{x} is not built in"),
    };
    write(&a[3], &v, kk); eprintln!("{} {} {:.2}s", a[1], a[2].rsplit('/').next().unwrap(), start.elapsed().as_secs_f64());
}
