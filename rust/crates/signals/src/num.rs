//! pandas / numpy numerics, reproduced operation by operation so results match bit for bit:
//! rolling mean (Kahan add/remove, GH#42064 same-value rule), rolling max/min, rolling quantile (linear),
//! ewm mean (adjust=False), numpy pairwise sum, pandas mean/std, percentile row rank (average ties).
pub const NAN: f64 = f64::NAN;

/// numpy's pairwise summation (float64, contiguous): what Series.sum() returns.
pub fn np_sum(a: &[f64]) -> f64 {
    let n = a.len();
    if n < 8 {
        let mut r = 0.0;
        for &x in a {
            r += x;
        }
        r
    } else if n <= 128 {
        let mut r = [a[0], a[1], a[2], a[3], a[4], a[5], a[6], a[7]];
        let mut i = 8;
        while i < n - (n % 8) {
            for j in 0..8 {
                r[j] += a[i + j];
            }
            i += 8;
        }
        let mut res = ((r[0] + r[1]) + (r[2] + r[3])) + ((r[4] + r[5]) + (r[6] + r[7]));
        while i < n {
            res += a[i];
            i += 1;
        }
        res
    } else {
        let mut n2 = n / 2;
        n2 -= n2 % 8;
        np_sum(&a[..n2]) + np_sum(&a[n2..])
    }
}

/// Series.mean() (skipna) of values without NaN.
pub fn mean(a: &[f64]) -> f64 {
    if a.is_empty() { NAN } else { np_sum(a) / a.len() as f64 }
}

/// Series.std() (ddof=1), pandas nanvar formula.
pub fn std(a: &[f64]) -> f64 {
    let n = a.len();
    if n < 2 {
        return NAN;
    }
    let avg = np_sum(a) / n as f64;
    let sq: Vec<f64> = a.iter().map(|x| (avg - x) * (avg - x)).collect();
    let v = np_sum(&sq) / (n - 1) as f64;
    v.sqrt()
}

fn prep(v: f64) -> f64 {
    if v.is_infinite() { NAN } else { v }
}

/// Series.rolling(w, min_periods=minp).mean()
pub fn rolling_mean(values: &[f64], w: usize, minp: usize) -> Vec<f64> {
    let vals: Vec<f64> = values.iter().map(|&v| prep(v)).collect();
    let n = vals.len();
    let mut out = vec![NAN; n];
    let (mut comp_add, mut comp_rem, mut sum_x) = (0.0f64, 0.0f64, 0.0f64);
    let (mut nobs, mut neg_ct) = (0i64, 0i64);
    let mut prev_value = 0.0f64;
    let mut same: i64 = 0;
    let add = |val: f64, nobs: &mut i64, sum_x: &mut f64, neg_ct: &mut i64, comp: &mut f64, same: &mut i64, prev: &mut f64| {
        if val == val {
            *nobs += 1;
            let y = val - *comp;
            let t = *sum_x + y;
            *comp = t - *sum_x - y;
            *sum_x = t;
            if val.is_sign_negative() {
                *neg_ct += 1;
            }
            if val == *prev {
                *same += 1;
            } else {
                *same = 1;
            }
            *prev = val;
        }
    };
    for i in 0..n {
        let s = (i + 1).saturating_sub(w);
        let e = i + 1;
        if i == 0 {
            comp_add = 0.0;
            comp_rem = 0.0;
            sum_x = 0.0;
            nobs = 0;
            neg_ct = 0;
            prev_value = vals[s];
            same = 0;
            for j in s..e {
                add(vals[j], &mut nobs, &mut sum_x, &mut neg_ct, &mut comp_add, &mut same, &mut prev_value);
            }
        } else {
            let ps = i.saturating_sub(w); // start[i-1]
            for j in ps..s {
                let val = vals[j];
                if val == val {
                    nobs -= 1;
                    let y = -val - comp_rem;
                    let t = sum_x + y;
                    comp_rem = t - sum_x - y;
                    sum_x = t;
                    if val.is_sign_negative() {
                        neg_ct -= 1;
                    }
                }
            }
            add(vals[i], &mut nobs, &mut sum_x, &mut neg_ct, &mut comp_add, &mut same, &mut prev_value);
        }
        out[i] = if nobs >= minp as i64 && nobs > 0 {
            let mut r = sum_x / nobs as f64;
            if same >= nobs {
                r = prev_value;
            } else if neg_ct == 0 && r < 0.0 {
                r = 0.0;
            } else if neg_ct == nobs && r > 0.0 {
                r = 0.0;
            }
            r
        } else {
            NAN
        };
    }
    out
}

fn rolling_ext(values: &[f64], w: usize, minp: usize, is_max: bool) -> Vec<f64> {
    let n = values.len();
    let mut out = vec![NAN; n];
    for i in 0..n {
        let s = (i + 1).saturating_sub(w);
        let mut cnt = 0usize;
        let mut best = NAN;
        for &v in &values[s..=i] {
            let v = prep(v);
            if v == v {
                cnt += 1;
                if best != best || (is_max && v > best) || (!is_max && v < best) {
                    best = v;
                }
            }
        }
        if cnt >= minp && cnt > 0 {
            out[i] = best;
        }
    }
    out
}

pub fn rolling_max(values: &[f64], w: usize, minp: usize) -> Vec<f64> {
    rolling_ext(values, w, minp, true)
}

pub fn rolling_min(values: &[f64], w: usize, minp: usize) -> Vec<f64> {
    rolling_ext(values, w, minp, false)
}

/// Series.rolling(w, min_periods=minp).quantile(q) (linear interpolation, skip-list semantics)
pub fn rolling_quantile(values: &[f64], w: usize, minp: usize, q: f64) -> Vec<f64> {
    let n = values.len();
    let mut out = vec![NAN; n];
    let mut sorted: Vec<f64> = Vec::with_capacity(w + 1);
    for i in 0..n {
        let v = prep(values[i]);
        if v == v {
            let p = sorted.partition_point(|x| *x < v);
            sorted.insert(p, v);
        }
        if i >= w {
            let old = prep(values[i - w]);
            if old == old {
                let p = sorted.partition_point(|x| *x < old);
                sorted.remove(p);
            }
        }
        let nobs = sorted.len();
        if nobs >= minp && nobs > 0 {
            if nobs == 1 {
                out[i] = sorted[0];
            } else {
                let f = q * (nobs - 1) as f64;
                let idx = f as usize;
                out[i] = if f == idx as f64 {
                    sorted[idx]
                } else {
                    let (lo, hi) = (sorted[idx], sorted[idx + 1]);
                    lo + (hi - lo) * (f - idx as f64)
                };
            }
        }
    }
    out
}

/// Series.ewm(alpha=1/n, adjust=False[, min_periods]).mean() (pandas passes alpha through com = (1-alpha)/alpha)
pub fn ewm_mean_alpha(vals: &[f64], alpha_in: f64, minp: usize) -> Vec<f64> {
    let n = vals.len();
    let mut out = vec![NAN; n];
    if n == 0 {
        return out;
    }
    let minp = minp.max(1);
    let com = (1.0 - alpha_in) / alpha_in;
    let alpha = 1.0 / (1.0 + com);
    let old_wt_factor = 1.0 - alpha;
    let new_wt = alpha;
    let mut weighted = vals[0];
    let mut nobs = (weighted == weighted) as usize;
    out[0] = if nobs >= minp { weighted } else { NAN };
    let mut old_wt = 1.0f64;
    for i in 1..n {
        let cur = vals[i];
        let obs = cur == cur;
        nobs += obs as usize;
        if weighted == weighted {
            // ignore_na = False: the weight decays on every row
            old_wt *= old_wt_factor;
            if obs {
                if weighted != cur {
                    weighted = old_wt * weighted + new_wt * cur;
                    weighted /= old_wt + new_wt;
                }
                old_wt = 1.0;
            }
        } else if obs {
            weighted = cur;
        }
        out[i] = if nobs >= minp { weighted } else { NAN };
    }
    out
}

/// One row of DataFrame.rank(axis=1, pct=True): average rank of ties / number of non-NaN values.
pub fn pct_rank_row(row: &[f64]) -> Vec<f64> {
    let mut idx: Vec<usize> = (0..row.len()).filter(|&j| row[j] == row[j]).collect();
    let cnt = idx.len() as f64;
    let mut out = vec![NAN; row.len()];
    idx.sort_by(|&a, &b| row[a].partial_cmp(&row[b]).unwrap());
    let mut i = 0;
    while i < idx.len() {
        let mut j = i;
        while j + 1 < idx.len() && row[idx[j + 1]] == row[idx[i]] {
            j += 1;
        }
        let dups = (j - i + 1) as f64;
        let mut sum_ranks = 0.0;
        for k in i..=j {
            sum_ranks += (k + 1) as f64;
        }
        for k in i..=j {
            out[idx[k]] = sum_ranks / dups / cnt;
        }
        i = j + 1;
    }
    out
}

pub fn shift(v: &[f64], k: usize) -> Vec<f64> {
    (0..v.len()).map(|i| if i >= k { v[i - k] } else { NAN }).collect()
}
