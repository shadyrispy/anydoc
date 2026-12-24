//! 激活函数与归约类数值内核（softmax / 层归一化）。
//!
//! # 多项式近似
//!
//! erf / exp 用手写的向量多项式，这既影响速度也影响**数值逐位一致**：
//!
//! - `erf`：Abramowitz & Stegun 7.1.26，|err| < 1.5e-7，branch-free。
//!   erf(-x) = -erf(x)，取 |x| 算、末尾还原符号。
//! - `exp`：range-reduce 到 k·ln2 + r，r 上多项式，按 2^k 缩放。
//!   ±88 截断保证两端饱和与 libm 路径一致（1/(1+inf) == 0）。
//!
//! 标量版 [`erf1`] / [`exp1`] 是向量版的**逐 lane 镜像**（同样的
//! `mul_add` 序列、同样的 round-ties-even），因此标量与 SIMD 逐位一致——
//! 这是把 scalar 当判据的前提。标量尾巴沿用同一多项式，不用 libm：
//! libm 与向量版本本就不逐位一致。
//!
//! 已声明的偏差：与 libm 参考相比有 ≤1 ulp 量级的系统性差异（多项式
//! 近似与两段拆分的固有舍入）；引擎内部各实现之间不受影响，仍逐位
//! 一致。

/// `exp(x)`：`exp256_ps` 的标量镜像（f32）。
///
/// 运算序列：截断到 ±88 → k = round_ties_even(x·inv_ln2) →
/// r = x − k·ln2_hi − k·ln2_lo（两段拆开保精度）→ 7 项多项式（Horner，
/// mul_add）→ 乘 2^k（指数位直接拼）。
#[inline]
#[allow(clippy::approx_constant)] //  字面值照抄：换 std 常数会破坏逐位一致
pub fn exp1(x: f32) -> f32 {
    const LN2_HI: f32 = 0.693_147_2;
    const LN2_LO: f32 = -2.980_232_2e-8;
    const INV_LN2: f32 = 1.442_695;
    let x = x.min(88.0).max(-88.0);
    let kf = (x * INV_LN2).round_ties_even();
    // fnmadd 镜像（GCC 对 x86::exp256_ps 的收缩形态，见那里的注释）
    let r = (-kf).mul_add(LN2_HI, x);
    let r = (-kf).mul_add(LN2_LO, r);
    let mut p = 1.0f32 / 720.0;
    p = p.mul_add(r, 1.0 / 120.0);
    p = p.mul_add(r, 1.0 / 24.0);
    p = p.mul_add(r, 1.0 / 6.0);
    p = p.mul_add(r, 0.5);
    p = p.mul_add(r, 1.0);
    p = p.mul_add(r, 1.0);
    let ki = (kf as i32).wrapping_add(127);
    // 2^ki：直接拼指数位。kf ∈ [-127, 127]（±88 截断后），ki ∈ [0, 254]。
    f32::from_bits((ki as u32) << 23) * p
}

/// `erf(x)`：`erf256_ps` 的标量镜像（f32），A&S 7.1.26。
#[inline]
#[allow(clippy::approx_constant)] // 同上：0.3275911 等系数是 A&S 7.1.26 原文
#[allow(clippy::excessive_precision)] //  原字面值照抄：f32 舍入位级锁定
pub fn erf1(x: f32) -> f32 {
    let ax = f32::from_bits(x.to_bits() & 0x7fff_ffff); // andnot(-0.0)
    let t = 1.0f32 / 0.327_591_1f32.mul_add(ax, 1.0);
    let mut p = 1.061_405_4f32;
    p = p.mul_add(t, -1.453152027);
    p = p.mul_add(t, 1.421413741);
    p = p.mul_add(t, -0.284496736);
    p = p.mul_add(t, 0.254_829_6);
    p *= t;
    let e = exp1(ax * (0.0 - ax));
    // fnmadd 镜像（同上）
    let r = (-p).mul_add(e, 1.0);
    f32::from_bits(r.to_bits() | (x.to_bits() & 0x8000_0000)) // 还原符号
}

/// 内核可以折进自己输出的激活（
/// 让图优化能删掉紧随其后的激活节点）。
///
/// 它作用在**已写出的输出**上，不是累加器上——变换累加器会把 erf 的除法和
/// 常数拖进占满 16 个 YMM 的循环（det_small 慢 5.3%）；读回刚 store 的数据
/// 不占 GEMM 寄存器，而且还在 cache 里。
#[derive(Clone, Copy, Debug)]
pub struct Activation {
    /// 激活种类。
    pub kind: ActKind,
    /// GELU 的除数系数（c1，默认 √2）。
    pub c1: f32,
    /// GELU 的加数（c2，默认 1）。
    pub c2: f32,
    /// GELU 的乘数（c3，默认 0.5）。
    pub c3: f32,
}

/// 激活种类。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActKind {
    /// 无。
    None,
    /// `c3·x·(erf(x/c1) + c2)`。
    Gelu,
    /// `max(0, x)`。常量不用，但留着 c1/c2/c3 让 `Activation` 保持 Copy+定长。
    Relu,
}

impl Default for Activation {
    #![allow(clippy::approx_constant)] // erf 的多项式常数
    fn default() -> Self {
        Self {
            kind: ActKind::None,
            c1: 1.414_213_5,
            c2: 1.0,
            c3: 0.5,
        }
    }
}

impl Activation {
    /// 是否有激活要做。
    pub fn is_on(&self) -> bool {
        self.kind != ActKind::None
    }
    /// 构造一个 GELU 激活（v6 图里出现的那组常数）。
    pub fn gelu(c1: f32, c2: f32, c3: f32) -> Self {
        Self {
            kind: ActKind::Gelu,
            c1,
            c2,
            c3,
        }
    }
    /// 构造一个 ReLU 激活。
    pub fn relu() -> Self {
        Self {
            kind: ActKind::Relu,
            ..Default::default()
        }
    }
}

/// 就地施加 `act` 到 `p`（`apply_act`）。
///
/// 与 `gelu_inplace` 用同一组表达式、同一顺序——这里成立的唯一理由是它
/// **精确**：读回的值就是刚写出的值。
pub fn apply_act(p: &mut [f32], act: &Activation) {
    if !act.is_on() || p.is_empty() {
        return;
    }
    match act.kind {
        ActKind::Gelu => gelu_inplace(p, act.c1, act.c2, act.c3),
        ActKind::Relu => relu_inplace(p),
        ActKind::None => {}
    }
}

// ================================================================ 区间标量判据
// arch 分发层的标量分支与 SIMD 对拍的基准：与向量版同样的表达式、同样的
// 顺序，区间语义（[b, e) 裸指针）与向量内核一致。

/// `y = max(0, x)`，区间 `[b, e)`。NaN→0。
///
/// # Safety
///
/// 区间 `[b, e)` 必须与并发调用者不相交。
#[allow(unsafe_op_in_unsafe_fn)] // 裸指针循环：前置条件见 # Safety 段
pub(crate) unsafe fn relu_seg_scalar(t: *mut f32, b: usize, e: usize) {
    for i in b..e {
        let v = *t.add(i);
        *t.add(i) = if v > 0.0 { v } else { 0.0 };
    }
}

/// `y = clip(0, 1, fma(x, alpha, beta))`，区间 `[b, e)`。
///
/// # Safety
///
/// 区间 `[b, e)` 必须与并发调用者不相交；`x`/`y` 等长。
#[allow(unsafe_op_in_unsafe_fn)] // 裸指针循环：前置条件见 # Safety 段
pub(crate) unsafe fn hardsigmoid_seg_scalar(
    x: *const f32,
    y: *mut f32,
    b: usize,
    e: usize,
    alpha: f32,
    beta: f32,
) {
    for i in b..e {
        // v = fma(x, alpha, beta)；clamp 顺序与向量版一致：max(0, min(1, v))
        let v = (*x.add(i)).mul_add(alpha, beta);
        *y.add(i) = if v < 0.0 {
            0.0
        } else if v > 1.0 {
            1.0
        } else {
            v
        };
    }
}

/// `y = 1 / (1 + exp1(-x))`，区间 `[b, e)`。
///
/// # Safety
///
/// 区间 `[b, e)` 必须与并发调用者不相交；`x`/`y` 等长。
#[allow(unsafe_op_in_unsafe_fn)] // 裸指针循环：前置条件见 # Safety 段
pub(crate) unsafe fn sigmoid_seg_scalar(x: *const f32, y: *mut f32, b: usize, e: usize) {
    for i in b..e {
        *y.add(i) = 1.0f32 / (1.0f32 + exp1(-*x.add(i)));
    }
}

/// `t = c3·t·(erf1(t/c1) + c2)`，就地，区间 `[b, e)`。
///
/// # Safety
///
/// 区间 `[b, e)` 必须与并发调用者不相交。
#[allow(unsafe_op_in_unsafe_fn)] // 裸指针循环：前置条件见 # Safety 段
pub(crate) unsafe fn gelu_seg_scalar(t: *mut f32, b: usize, e: usize, c1: f32, c2: f32, c3: f32) {
    let inv_c1 = 1.0f32 / c1;
    for i in b..e {
        let v = *t.add(i);
        *t.add(i) = c3 * v * (erf1(v * inv_c1) + c2);
    }
}

/// `t = clip(t, lo, hi)`，就地，区间 `[b, e)`。NaN 穿透（比较链语义）。
///
/// # Safety
///
/// 区间 `[b, e)` 必须与并发调用者不相交。
#[allow(unsafe_op_in_unsafe_fn)] // 裸指针循环：前置条件见 # Safety 段
pub(crate) unsafe fn clip_seg_scalar(t: *mut f32, b: usize, e: usize, lo: f32, hi: f32) {
    for i in b..e {
        let v = *t.add(i);
        let m = if v < lo { lo } else { v }; // max(v, lo)
        *t.add(i) = if hi < m { hi } else { m }; // min(m, hi)
    }
}

/// `y = max(0, x)`，就地。`v > 0 ? v : 0` 的写法保留 NaN→0 的语义。
pub fn relu_inplace(t: &mut [f32]) {
    let tp = par::SyncPtr::new(t.as_mut_ptr());
    let n = t.len();
    par::parallel_for_elems(n, n, |b, e| {
        // SAFETY: 区间 [b, e) 与其他并行块不相交。
        unsafe { crate::arch::relu_seg(tp.get(), b, e) };
    });
}

/// `y = clip(0, 1, x·alpha + beta)`。PP-OCR 的 HardSigmoid（mobile 版，
/// alpha=1/6、beta=1/2）走这里。
pub fn hardsigmoid(x: &[f32], alpha: f32, beta: f32, y: &mut [f32]) {
    assert_eq!(x.len(), y.len(), "hardsigmoid: size mismatch");
    let yp = par::SyncPtr::new(y.as_mut_ptr());
    let n = x.len();
    par::parallel_for_elems(n, n, |b, e| {
        // SAFETY: 区间 [b, e) 与其他并行块不相交；x/y 等长已断言。
        unsafe { crate::arch::hardsigmoid_seg(x.as_ptr(), yp.get(), b, e, alpha, beta) };
    });
}

/// `y = 1 / (1 + exp(-x))`（整张量，拷贝语义）。
///
/// det 的 sigmoid 面是 1x1x1504x1984（3M 元素）：逐元素调 libm 的标量
/// 版比向量版慢一个数量级。
pub fn sigmoid_tensor(x: &[f32], y: &mut [f32]) {
    assert_eq!(x.len(), y.len(), "sigmoid: size mismatch");
    let yp = par::SyncPtr::new(y.as_mut_ptr());
    let n = x.len();
    par::parallel_for_elems(n, n, |b, e| {
        // SAFETY: 区间 [b, e) 与其他并行块不相交；x/y 等长已断言。
        unsafe { crate::arch::sigmoid_seg(x.as_ptr(), yp.get(), b, e) };
    });
}

/// `t = c3·t·(erf(t/c1) + c2)`，就地。融合 GELU：图导出器会把它拆成
/// Div/Erf/Add/Mul/Mul 五个节点，这里一趟做完。
pub fn gelu_inplace(t: &mut [f32], c1: f32, c2: f32, c3: f32) {
    let tp = par::SyncPtr::new(t.as_mut_ptr());
    let n = t.len();
    par::parallel_for_elems(n, n, |b, e| {
        // SAFETY: 区间 [b, e) 与其他并行块不相交。
        unsafe { crate::arch::gelu_seg(tp.get(), b, e, c1, c2, c3) };
    });
}

/// `t = erf(t)`，就地（未融合路径用）。
pub fn erf_inplace(t: &mut [f32]) {
    let tp = par::SyncPtr::new(t.as_mut_ptr());
    let n = t.len();
    par::parallel_for_elems(n, n, |b, e| {
        // SAFETY: 元素区间 [b, e) 与其他并行块不相交。
        let seg = unsafe { tp.offset(b).slice(e - b) };
        for v in seg.iter_mut() {
            *v = erf1(*v);
        }
    });
}

/// `t = clip(t, lo, hi)`，就地。比较写法与标量版一致（NaN 穿透）。
pub fn clip_inplace(t: &mut [f32], lo: f32, hi: f32) {
    let tp = par::SyncPtr::new(t.as_mut_ptr());
    let n = t.len();
    par::parallel_for_elems(n, n, |b, e| {
        // SAFETY: 区间 [b, e) 与其他并行块不相交。
        unsafe { crate::arch::clip_seg(tp.get(), b, e, lo, hi) };
    });
}

/// `y = clip(x, lo, hi)`（拷贝语义）。
pub fn clip_tensor(x: &[f32], lo: f32, hi: f32, y: &mut [f32]) {
    assert_eq!(x.len(), y.len(), "clip: size mismatch");
    y.copy_from_slice(x);
    clip_inplace(y, lo, hi);
}

/// 8-lane 求和，**严格镜像 `hsum256_ps` 的结合顺序**：
/// `((v0+v4)+(v1+v5)) + ((v2+v6)+(v3+v7))`。
///
/// 浮点加法不可结合，softmax 的和必须与 AVX2 版同序才能逐位一致。
#[inline]
fn hsum8(v: &[f32; 8]) -> f32 {
    let t = [v[0] + v[4], v[1] + v[5], v[2] + v[6], v[3] + v[7]];
    (t[0] + t[1]) + (t[2] + t[3])
}

/// 最后一维 softmax，就地。`shape` 是 `t` 的形状。
///
/// 单元是整行（`inner` 个元素），不是元素——行数才是 grain。
pub fn softmax_last_dim(t: &mut [f32], inner: usize) {
    assert!(
        t.len().is_multiple_of(inner),
        "softmax: size not multiple of inner"
    );
    let outer = t.len() / inner;
    let tp = par::SyncPtr::new(t.as_mut_ptr());
    par::parallel_for_units(outer, |b, e| {
        for o in b..e {
            // SAFETY: 行 o 与其他并行块不相交。
            unsafe { crate::arch::softmax_row(tp.get().add(o * inner), inner) };
        }
    });
}

/// rec 输出头的融合收尾：`row += bias` → softmax → argmax，只回写每行
/// `(p_argmax, idx)` 两列。
///
/// `logits` 是 `[rows, inner]` 的 MatMul 输出，调用后内容会被 exp 值覆盖；
/// `bias` 长度 1（标量广播）或 `inner`（逐列广播，与旧 Add 节点的
/// `[B,T,C] + [C]` 一致）。`pairs[r*2] = p_argmax`，
/// `pairs[r*2+1] = f32::from_bits(argmax)`，供 `ctc_decode_pairs` 读取。
///
/// 数值契约：与旧路径 `Add → Softmax(axis=末维) → ctc_decode` **逐位一致**。
/// 有限 logits 走与 SIMD 内核同序的 8-lane 镜像；含 NaN/±inf（或加 bias
/// 后溢出）的行回退到真正的 `arch::softmax_row`，连 NaN 的 max 语义都与旧
/// 路径相同。
pub fn softmax_bias_argmax_pairs(
    logits: &mut [f32],
    bias: &[f32],
    inner: usize,
    pairs: &mut [f32],
) {
    assert!(inner > 0, "softmax_bias_argmax: inner=0");
    assert!(
        logits.len().is_multiple_of(inner),
        "softmax_bias_argmax: size not multiple of inner"
    );
    assert!(
        bias.len() == 1 || bias.len() == inner,
        "softmax_bias_argmax: bias len {} not 1 or inner {}",
        bias.len(),
        inner
    );
    let rows = logits.len() / inner;
    assert_eq!(
        pairs.len(),
        rows * 2,
        "softmax_bias_argmax: pairs 长度应为 rows*2"
    );
    if rows == 0 {
        return;
    }
    let lp = par::SyncPtr::new(logits.as_mut_ptr());
    let bp = par::SyncPtr::new(bias.as_ptr() as *mut f32);
    let pp = par::SyncPtr::new(pairs.as_mut_ptr());
    let blen = bias.len();
    par::parallel_for_units(rows, move |b, e| {
        for r in b..e {
            // SAFETY: 行 r 与输出 r 均与其他并行块不相交；bias 只读。
            unsafe {
                crate::arch::softmax_bias_argmax_row(
                    lp.get().add(r * inner),
                    bp.get(),
                    blen,
                    inner,
                    pp.get().add(r * 2),
                )
            };
        }
    });
}

/// softmax 一行的标量判据：max / exp / 归约按 8-lane 结构逐 lane 镜像向量
/// 内核，水平归约走 [`hsum8`] 的结合树。行宽不足 8 时逐元素。
///
/// 行必须凑满一个向量再首次读：不满时多余的 lane 会读到**下一行**，
/// mx 偏大、每个 exp 下溢、结果是 0·inf。
///
/// # Safety
///
/// `row` 指向 `inner` 个可读写元素，且该行与其他并行块不相交。
#[allow(unsafe_op_in_unsafe_fn)] // 裸指针循环：前置条件见 # Safety 段
pub(crate) unsafe fn softmax_row_scalar(row: *mut f32, inner: usize) {
    let row = std::slice::from_raw_parts_mut(row, inner);
    // 行最大值。max 逐位与顺序无关（NaN 除外，这里不会出现）。
    let mut i = 0;
    let mut acc = [0f32; 8];
    let mut mx = if inner >= 8 {
        let mut vmax = [row[0]; 8];
        // 镜像向量循环：逐 lane max
        while i + 8 <= inner {
            for j in 0..8 {
                if row[i + j] > vmax[j] {
                    vmax[j] = row[i + j];
                }
            }
            i += 8;
        }
        let mut m = vmax[0];
        for j in 1..8 {
            if vmax[j] > m {
                m = vmax[j];
            }
        }
        m
    } else {
        i = 1;
        row[0]
    };
    while i < inner {
        if row[i] > mx {
            mx = row[i];
        }
        i += 1;
    }
    // exp 阶段：逐 lane 累加（vsum），随后按 hsum8 的结合顺序归约。
    let mut sum = 0.0f32;
    let mut i2 = 0;
    if inner >= 8 {
        while i2 + 8 <= inner {
            for j in 0..8 {
                let ev = exp1(row[i2 + j] - mx);
                row[i2 + j] = ev;
                acc[j] += ev;
            }
            i2 += 8;
        }
        sum = hsum8(&acc);
    }
    while i2 < inner {
        row[i2] = exp1(row[i2] - mx);
        sum += row[i2];
        i2 += 1;
    }
    // 除法拆成乘 1/sum（inv = 1.f/sum 然后逐元素乘）
    let inv = 1.0f32 / sum;
    for v in row.iter_mut() {
        *v *= inv;
    }
}

/// `row[c] * inv` 上做与 `ctc_decode` 完全相同的第一严格最大扫描。
#[inline]
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn argmax_scaled(row: *const f32, inner: usize, inv: f32) -> (usize, f32) {
    let mut best = 0usize;
    let mut bestv = *row * inv;
    for c in 1..inner {
        let v = *row.add(c) * inv;
        if v > bestv {
            best = c;
            bestv = v;
        }
    }
    (best, bestv)
}

#[inline]
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn write_pair(out: *mut f32, idx: usize, p: f32) {
    *out = p;
    *out.add(1) = f32::from_bits(idx as u32);
}

/// [`softmax_bias_argmax_pairs`] 的标量判据（NEON/AVX2 缺席或行宽 < 8）。
///
/// 有限行逐条镜像 `softmax_row_scalar`（max / 8-lane 累加 / `hsum8`），只是
/// 在每个元素上先做旧 Add 的 `row + bias`，并省掉最后的 scale 写回——argmax
/// 扫描时现算 `ev * inv`，与旧 softmax 的输出逐位相同。
///
/// # Safety
///
/// `row` 指向 `inner` 个可读写元素；`bias` 指向 `blen`（1 或 `inner`）个
/// 只读元素；`out` 指向 2 个可写元素。三者均与其他并行块不相交。
#[allow(unsafe_op_in_unsafe_fn)]
pub(crate) unsafe fn softmax_bias_argmax_row_scalar(
    row: *mut f32,
    bias: *const f32,
    blen: usize,
    inner: usize,
    out: *mut f32,
) {
    let scalar_bias = blen == 1;
    let b = |i: usize| -> f32 {
        if scalar_bias {
            *bias
        } else {
            *bias.add(i)
        }
    };

    // max 阶段与 softmax_row_scalar 同构；同时探测非有限值（含加 bias 后
    // 溢出）。非有限行走真正的 arch 内核，保证 NaN 的 max 语义也一致。
    let mut i = 0usize;
    let mut acc = [0f32; 8];
    let mut nonfinite = false;
    let mut mx = if inner >= 8 {
        let mut vmax = [*row + b(0); 8];
        while i + 8 <= inner {
            for j in 0..8 {
                let v = *row.add(i + j) + b(i + j);
                if !v.is_finite() {
                    nonfinite = true;
                }
                if v > vmax[j] {
                    vmax[j] = v;
                }
            }
            i += 8;
        }
        let mut m = vmax[0];
        for j in 1..8 {
            if vmax[j] > m {
                m = vmax[j];
            }
        }
        m
    } else {
        i = 1;
        let v = *row + b(0);
        if !v.is_finite() {
            nonfinite = true;
        }
        v
    };
    while i < inner {
        let v = *row.add(i) + b(i);
        if !v.is_finite() {
            nonfinite = true;
        }
        if v > mx {
            mx = v;
        }
        i += 1;
    }

    if nonfinite {
        for i in 0..inner {
            let p = row.add(i);
            *p += b(i);
        }
        crate::arch::softmax_row(row, inner);
        let mut best = 0usize;
        let mut bestv = *row;
        for c in 1..inner {
            let v = *row.add(c);
            if v > bestv {
                best = c;
                bestv = v;
            }
        }
        write_pair(out, best, bestv);
        return;
    }

    // exp 阶段：与 softmax_row_scalar 相同的 8-lane 累加顺序。
    let mut sum = 0.0f32;
    let mut i2 = 0usize;
    if inner >= 8 {
        while i2 + 8 <= inner {
            for j in 0..8 {
                let ev = exp1((*row.add(i2 + j) + b(i2 + j)) - mx);
                *row.add(i2 + j) = ev;
                acc[j] += ev;
            }
            i2 += 8;
        }
        sum = hsum8(&acc);
    }
    while i2 < inner {
        let ev = exp1((*row.add(i2) + b(i2)) - mx);
        *row.add(i2) = ev;
        sum += ev;
        i2 += 1;
    }
    let inv = 1.0f32 / sum;
    let (best, bestv) = argmax_scaled(row, inner, inv);
    write_pair(out, best, bestv);
}

use crate::par;

/// 任意 axis 的 softmax 通用路径（`softmax_axis` 的非末维分支）。
///
/// 段布局：`seg(m) = t[(o·mid + m)·inner + i]`，m 是归约维。
/// core 是 `forbid(unsafe_code)` 的，所以这条带裸指针并行路径住在 kernels。
/// 通用路径用 `exp1`（与向量版同一多项式），与 libm 参考有 ≤1 ulp 量级
/// 的差异。末维 softmax 别走这条，
/// 用 [`softmax_last_dim`]（有向量内核）。
pub fn softmax_axis_generic(t: &mut [f32], outer: i64, mid: i64, inner: i64) {
    let tp = par::SyncPtr::new(t.as_mut_ptr());
    par::parallel_for(outer.min(1 << 30) as usize, 1, |o0, o1| {
        for o in o0 as i64..o1 as i64 {
            for i in 0..inner {
                // SAFETY: 每段跨 mid、步长 inner，与其他并行块不相交；
                // 范围由 outer×mid×inner == t.len() 保证。
                unsafe {
                    let base = tp.get().offset(((o * mid) * inner + i) as isize);
                    let mut mx = *base;
                    for m in 1..mid {
                        let v = *base.offset((m * inner) as isize);
                        if v > mx {
                            mx = v;
                        }
                    }
                    let mut sum = 0f32;
                    for m in 0..mid {
                        let p = base.offset((m * inner) as isize);
                        let ev = exp1(*p - mx);
                        *p = ev;
                        sum += ev;
                    }
                    let inv = 1.0f32 / sum;
                    for m in 0..mid {
                        let p = base.offset((m * inner) as isize);
                        *p *= inv;
                    }
                }
            }
        }
    });
}
/// `t = sqrt(t)`，就地。IEEE 精确（硬件指令）。
/// 放 kernels：core forbid(unsafe)，而并行就地遍历这里需要 SyncPtr。
pub fn sqrt_inplace(t: &mut [f32]) {
    let tp = par::SyncPtr::new(t.as_mut_ptr());
    let n = t.len();
    par::parallel_for(n, 256, |b, e| {
        // SAFETY: 区间 [b, e) 与其他并行块不相交。
        let seg = unsafe { tp.offset(b).slice(e - b) };
        for v in seg.iter_mut() {
            *v = v.sqrt();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 多项式近似的精度与形态。
    ///
    /// erf 的解析误差界是 |err| ≤ 1.5e-7（A&S 7.1.26），但 f32 中间量舍入
    /// 再叠 1~2 ulp（中段值在 1 附近，ulp≈6e-8），实测总绝对误差到 ~2.7e-7
    /// ——容差放 5e-7。这个测试同时是系数抄录的守卫：抄错一位会差出
    /// 数量级。exp 与 f64 参考比相对误差。
    #[test]
    fn erf_exp_polynomial_accuracy() {
        // erf 的已知值（双精度参考）
        let known: &[(f32, f64)] = &[
            (0.0, 0.0),
            (0.1, 0.112_462_916_018_284_9),
            (0.25, 0.276_326_390_168_236_9),
            (0.5, 0.520_499_877_813_046_5),
            (1.0, 0.842_700_792_949_714_9),
            (1.5, 0.966_105_146_475_310_8),
            (2.0, 0.995_322_265_018_952_7),
            (3.0, 0.999_977_909_503_001_4),
            (4.0, 0.999_999_984_582_742_1),
            (6.0, 0.999_999_999_998_462_6),
        ];
        for &(x, r) in known {
            let got = erf1(x);
            assert!((got as f64 - r).abs() < 5e-7, "erf({x}) = {got}, ref {r}");
        }
        // exp：f64 参考。⚠ 误差是**系统性**的，三项来源（随 |kf| 线性增长，
        // |x|=68 实测 5.5e-6，|x|=88 上界 ~7.5e-6）：
        // 1. ln2 两段拆分不精确：hi=0.693147182 + lo=-2.98e-8（=2^-25，不是
        //    这个 hi 对应的余项）拼起来与 ln2 差 ~2.8e-8；
        // 2. kf·hi 是 f32 乘法，自身半个 ulp 的舍入（kf≈100 时 ~3e-6）——
        //    hi 是满精度 f32，kf·hi 并不精确（Cody-Waite 会选少位数的 hi）；
        // 3. 多项式截断 + Horner 舍入 ~1e-7。
        // ★ 不要改任何一个常数：改了就破坏位级一致。
        // 容差按最坏情况设 1e-5。
        let mut x = -80.0f32;
        while x <= 80.0 {
            let got = exp1(x);
            let refv = (x as f64).exp();
            let rel = ((got as f64) - refv).abs() / refv.max(1e-30);
            assert!(rel < 1e-5, "exp({x}) = {got}, rel {rel}");
            x += 0.07;
        }
        // 截断边界：±88 饱和行为
        assert_eq!(exp1(100.0), exp1(88.0));
        assert_eq!(exp1(-100.0), exp1(-88.0));
        // erf 奇函数与符号还原（位级：erf(-x) 与 -erf(x) 逐位相同）
        for v in [0.5f32, -1.25, 3.75, -5.5, 0.0] {
            assert_eq!(erf1(-v).to_bits(), (-erf1(v)).to_bits(), "erf odd at {v}");
        }
    }

    /// 旧路径判据：Add(bias) → 指定后端的 softmax 行内核 → ctc_decode 的
    /// 第一严格最大。直接在测试线程上调用，避免线程间 FPCR 状态漂移。
    fn old_row(row: &[f32], bias: &[f32], inner: usize, simd: bool) -> (u32, u32) {
        let mut r = row.to_vec();
        if bias.len() == 1 {
            for v in &mut r {
                *v += bias[0];
            }
        } else {
            for (v, &b) in r.iter_mut().zip(bias) {
                *v += b;
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: `r` 长度恰为 `inner`，测试线程独占该缓冲。
            unsafe {
                if simd && inner >= 8 {
                    crate::aarch64::softmax_row_neon(r.as_mut_ptr(), inner);
                } else {
                    softmax_row_scalar(r.as_mut_ptr(), inner);
                }
            }
        }
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: 同上，`r` 长度恰为 `inner`。
            unsafe {
                if simd && inner >= 8 {
                    crate::x86::softmax_row_vec(r.as_mut_ptr(), inner);
                } else {
                    softmax_row_scalar(r.as_mut_ptr(), inner);
                }
            }
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            let _ = simd;
            // SAFETY: `r` 长度恰为 `inner`。
            unsafe { softmax_row_scalar(r.as_mut_ptr(), inner) };
        }
        let mut best = 0usize;
        let mut bv = r[0];
        for (c, &v) in r.iter().enumerate().skip(1) {
            if v > bv {
                best = c;
                bv = v;
            }
        }
        (bv.to_bits(), best as u32)
    }

    /// 新路径：指定后端的融合行内核。
    fn new_row(row: &[f32], bias: &[f32], inner: usize, simd: bool) -> (u32, u32) {
        let mut r = row.to_vec();
        let mut p = [0f32; 2];
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: `r` 长度恰为 `inner`，`p` 为 2 元素，均测试线程独占。
            unsafe {
                if simd && inner >= 8 {
                    crate::aarch64::softmax_bias_argmax_row_neon(
                        r.as_mut_ptr(),
                        bias.as_ptr(),
                        bias.len(),
                        inner,
                        p.as_mut_ptr(),
                    );
                } else {
                    softmax_bias_argmax_row_scalar(
                        r.as_mut_ptr(),
                        bias.as_ptr(),
                        bias.len(),
                        inner,
                        p.as_mut_ptr(),
                    );
                }
            }
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            let _ = simd;
            // SAFETY: 同上，`r` 长度恰为 `inner`，`p` 为 2 元素。
            unsafe {
                softmax_bias_argmax_row_scalar(
                    r.as_mut_ptr(),
                    bias.as_ptr(),
                    bias.len(),
                    inner,
                    p.as_mut_ptr(),
                )
            };
        }
        (p[0].to_bits(), p[1].to_bits())
    }

    struct Xor(u64);
    impl Xor {
        fn f(&mut self) -> f32 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            let v = self.0.wrapping_mul(0x2545_F491_4F6C_DD1D);
            (((v >> 40) as i64 - (1 << 23)) as f64 / (1i64 << 23) as f64) as f32
        }
    }

    /// R4：`argmax(ev·inv)` 的 NEON 两遍扫描必须与标量严格扫描逐位同解
    /// （p_argmax 与下标），包含平局、近平局、全相等与真实行宽 6906。
    #[test]
    fn zd_r4_argmax_matches_scalar_scan() {
        use crate::par::set_zd_r4_for_test;
        let mut seed = 0x1234_5678u32;
        let mut rnd = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) as f32 / (1u32 << 24) as f32
        };
        for &inner in &[8usize, 9, 13, 37, 64, 257, 6906] {
            for &blen in &[1usize, inner] {
                let mut row = vec![0f32; inner];
                for v in row.iter_mut() {
                    *v = rnd() * 20.0 - 10.0;
                }
                // 平局：三处同值（含紧邻与跨 4-lane 边界的位置）
                row[1] = row[0];
                row[inner / 2] = row[0];
                let bias: Vec<f32> = if blen == 1 {
                    vec![0.25]
                } else {
                    (0..inner).map(|i| ((i * 7) % 13) as f32 * 0.1).collect()
                };
                let mut a = row.clone();
                let mut b = row.clone();
                let mut pa = [0f32; 2];
                let mut pb = [0f32; 2];
                set_zd_r4_for_test(Some(false));
                // SAFETY: 两个缓冲各自长为 inner，测试线程独占。
                unsafe {
                    crate::arch::softmax_bias_argmax_row(
                        a.as_mut_ptr(),
                        bias.as_ptr(),
                        blen,
                        inner,
                        pa.as_mut_ptr(),
                    );
                }
                set_zd_r4_for_test(Some(true));
                // SAFETY: 同上。
                unsafe {
                    crate::arch::softmax_bias_argmax_row(
                        b.as_mut_ptr(),
                        bias.as_ptr(),
                        blen,
                        inner,
                        pb.as_mut_ptr(),
                    );
                }
                set_zd_r4_for_test(None);
                assert_eq!(pa[0].to_bits(), pb[0].to_bits(), "p inner={inner} blen={blen}");
                assert_eq!(pa[1].to_bits(), pb[1].to_bits(), "idx inner={inner} blen={blen}");
                assert_eq!(
                    a.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    b.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    "ev row inner={inner} blen={blen}"
                );
            }
        }
        // 全相等行：严格 > 的平局取首个（下标 0）。
        let inner = 64usize;
        let row = vec![0.5f32; inner];
        let bias = vec![0f32; inner];
        let mut a = row.clone();
        let mut b = row;
        let mut pa = [0f32; 2];
        let mut pb = [0f32; 2];
        set_zd_r4_for_test(Some(false));
        // SAFETY: 缓冲长为 inner，测试线程独占。
        unsafe {
            crate::arch::softmax_bias_argmax_row(
                a.as_mut_ptr(),
                bias.as_ptr(),
                inner,
                inner,
                pa.as_mut_ptr(),
            );
        }
        set_zd_r4_for_test(Some(true));
        // SAFETY: 同上。
        unsafe {
            crate::arch::softmax_bias_argmax_row(
                b.as_mut_ptr(),
                bias.as_ptr(),
                inner,
                inner,
                pb.as_mut_ptr(),
            );
        }
        set_zd_r4_for_test(None);
        assert_eq!(pa[0].to_bits(), pb[0].to_bits());
        assert_eq!(pa[1], 0.0);
        assert_eq!(pb[1], 0.0);
    }

    #[test]
    fn softmax_bias_argmax_pairs_matches_old_bits() {
        // 生产路径在 FTZ/DAZ 下跑；测试线程也必须一致，否则极端值下
        // `1/sum` 的非正规数会在两条路径的线程间表现不同。
        crate::par::enable_flush_denormals();
        #[cfg(target_arch = "x86_64")]
        const SIMD: crate::Backend = crate::Backend::Avx2;
        #[cfg(target_arch = "aarch64")]
        const SIMD: crate::Backend = crate::Backend::Neon;
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        const SIMD: crate::Backend = crate::Backend::Scalar;
        let mut rng = Xor(0x1234_5678_9ABC_DEF1);
        let mut cases: Vec<(usize, Vec<f32>, Vec<f32>)> = Vec::new();
        for &inner in &[1usize, 4, 7, 8, 9, 13, 31, 64, 257, 6906] {
            for &blen in &[1usize, inner] {
                let mut logits = vec![0f32; 3 * inner];
                for v in &mut logits {
                    *v = rng.f() * 30.0;
                }
                // 极端形态：全相等、大幅值、NaN、±inf、加 bias 溢出。
                logits[inner] = logits[inner + inner / 2];
                logits[2 * inner] = f32::NAN;
                let mut bias = vec![0f32; blen];
                for b in &mut bias {
                    *b = rng.f() * 2.0;
                }
                cases.push((inner, logits.clone(), bias.clone()));
                // 大幅值（有限但 exp 会饱和）
                for v in &mut logits {
                    *v *= 1e37;
                }
                cases.push((inner, logits.clone(), bias.clone()));
                // ±inf / 溢出
                logits[0] = f32::INFINITY;
                bias[0] = f32::NEG_INFINITY;
                cases.push((inner, logits, bias));
            }
        }

        for (inner, logits, bias) in cases {
            let rows = logits.len() / inner;
            for simd in [false, true] {
                // 标量融合行遇到非有限值会回退到 `arch::softmax_row`；把它
                // 锁到与参考侧同一后端，避免测试线程默认 NEON 造成误判。
                let backend = if simd { SIMD } else { crate::Backend::Scalar };
                crate::force_backend(Some(backend));
                for r in 0..rows {
                    let row = &logits[r * inner..(r + 1) * inner];
                    let (want_p, want_i) = old_row(row, &bias, inner, simd);
                    let (got_p, got_i) = new_row(row, &bias, inner, simd);
                    assert_eq!(
                        got_p,
                        want_p,
                        "p mismatch inner={inner} rows={rows} r={r} simd={simd}"
                    );
                    assert_eq!(
                        got_i,
                        want_i,
                        "argmax mismatch inner={inner} rows={rows} r={r} simd={simd}"
                    );
                }
            }
        }
        crate::force_backend(None);

        // 公共并行入口的 smoke：有限行与逐行结果一致。
        let inner = 6906usize;
        let mut logits: Vec<f32> = (0..3 * inner).map(|i| ((i * 7) % 31) as f32 * 0.1).collect();
        let bias: Vec<f32> = (0..inner).map(|i| (i % 5) as f32 * 0.01).collect();
        let want: Vec<_> = (0..3)
            .map(|r| new_row(&logits[r * inner..(r + 1) * inner], &bias, inner, true))
            .collect();
        let mut pairs = vec![0f32; 6];
        softmax_bias_argmax_pairs(&mut logits, &bias, inner, &mut pairs);
        for (r, &(p, i)) in want.iter().enumerate() {
            assert_eq!(pairs[r * 2].to_bits(), p);
            assert_eq!(pairs[r * 2 + 1].to_bits(), i);
        }
    }
}
