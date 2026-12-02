// SPDX-License-Identifier: GPL-3.0-or-later

//! 通用 **MNA 装配器**：把器件模型与拓扑组合成可求解的电路。
//!
//! 设计要点（承接 `docs/component-library.md` §7）：
//!
//! - **器件只描述"端电压 → 流入器件的电流"**（`multiport` 闭包），不含拓扑、不含矩阵。
//! - 装配器用**数值雅可比**统一处理任意多端器件：
//!   `J_ij = ∂I_i/∂V_j`，然后按 `I ≈ J·V + (I₀ − J·V₀)` 线性化。
//!   → 好处：一个新器件只要写"电流函数"就能接进电路，不可能出现符号/矩阵写错；
//!   → 代价：每次牛顿迭代多算 `n+1` 次模型。对 3 端器件可忽略（见 §6 的预算表）。
//! - 电容用**后向欧拉**伴随模型（`g = C/dt`，并联电流源 `−g·v_prev`）。
//! - 非线性求解：**gmin 步进** + 阻尼牛顿，避免结器件初值敏感。
//! - 节点 0 恒为地（不进入方程组）。
//!
//! 用法（链式 builder）：
//!
//! ```ignore
//! let mut net = Netlist::<4>::new();
//! net.resistor(1, 0, 1_000.0)
//!    .diode(D_1N4148, 1, 0)
//!    .voltage_source(0, 1, 0, 0.0);   // 支路 0：Vin 节点 ← 地
//! net.set_voltage(0, 0.7);
//! let v = net.solve_dc();
//! ```

use crate::devices::{Bjt, BjtConsts, Diode, Jfet, Nmos, OpAmpModel, OpAmpState};

/// 地节点编号（电压恒为 0，不进入矩阵）
pub const GND: usize = 0;

/// 电阻的数值下限（1 mΩ）。
///
/// MNA 用"导纳"表示电阻，`R = 0` 会算出 `g = ∞`，矩阵立刻出 NaN，
/// 再被引擎的熔断器判定为异常 → **整块静音**。
/// 电位器拧到端点（`level = 1` 时下臂 = 0 Ω、`gain = 0` 时反馈电阻 = 0 Ω）
/// 正好会踩到这一点（DEVLOG E51）。
///
/// 1 mΩ 在数值上等效"短路"，与生成器里"开关闭合 = 1 mΩ"是同一个约定。
///
/// **数值代价**：1 mΩ = 1000 S，在稠密 LU 里会让条件数变差（尤其和 1 MΩ 的偏置网络共存时）。
/// 下游 Freedist 在 `level = 0` 端点跑过方波/阶跃，没有丢拍（`guard_trips` 为 0）；
/// 真要更极端可以调 [`Netlist::resid_tol`] 看残差，但**不要**为了让条件数好看而改这个常量 ——
/// "0 Ω 必须等价于短路"是电位器端点的物理约定。
pub const MIN_RESISTANCE: f64 = 1e-3;

/// 耦合电感（变压器）支持的最大绕组数。
///
/// 设计器将来只出 6 脚变压器（初/次级各带中心抽头 = 4 个绕组），
/// 4 是"够用且不至于把 L 矩阵求逆搞慢"的上限。
pub const MAX_WINDINGS: usize = 4;

/// n×n 求逆（Gauss-Jordan + 部分主元）。奇异返回 `None`。
fn invert_n(
    mut a: [[f64; MAX_WINDINGS]; MAX_WINDINGS],
    n: usize,
) -> Option<[[f64; MAX_WINDINGS]; MAX_WINDINGS]> {
    let mut inv = [[0.0; MAX_WINDINGS]; MAX_WINDINGS];
    for i in 0..n {
        inv[i][i] = 1.0;
    }
    for col in 0..n {
        // 部分主元：电感矩阵（含互感）条件数可能很大，必须选主元
        let mut pivot = col;
        let mut best = a[col][col].abs();
        for row in (col + 1)..n {
            let v = a[row][col].abs();
            if v > best {
                best = v;
                pivot = row;
            }
        }
        if !(best > 1e-300) {
            return None;
        }
        if pivot != col {
            a.swap(col, pivot);
            inv.swap(col, pivot);
        }
        let d = a[col][col];
        for c in 0..n {
            a[col][c] /= d;
            inv[col][c] /= d;
        }
        for row in 0..n {
            if row == col {
                continue;
            }
            let f = a[row][col];
            if f == 0.0 {
                continue;
            }
            for c in 0..n {
                a[row][c] -= f * a[col][c];
                inv[row][c] -= f * inv[col][c];
            }
        }
    }
    Some(inv)
}

/// 由**自感 + 耦合系数**构造完整电感矩阵：`L_ij = k_ij·√(L_i·L_j)`，`L_ii = L_i`。
///
/// 网表里的 `L` + `K` 就是这两个量；生成器把 `K` 折成矩阵时调用这里，
/// 保证"网表语义"只有一处实现。
///
/// `k` 只读上三角（下三角由对称性填充），对角线忽略。
/// **不自带校验**：`0 < k < 1` 与正定性由调用方（生成器）负责。
pub fn inductance_matrix(
    l: &[f64; MAX_WINDINGS],
    k: &[[f64; MAX_WINDINGS]; MAX_WINDINGS],
    n: usize,
) -> [[f64; MAX_WINDINGS]; MAX_WINDINGS] {
    let n = n.min(MAX_WINDINGS);
    let mut m = [[0.0; MAX_WINDINGS]; MAX_WINDINGS];
    for i in 0..n {
        m[i][i] = l[i];
        for j in 0..n {
            if i == j {
                continue;
            }
            m[i][j] = k[i][j] * (l[i] * l[j]).sqrt();
        }
    }
    m
}

/// 把电阻值夹到安全范围（非有限值/0/负数都变成 `MIN_RESISTANCE`）。
#[inline]
pub fn floor_resistance(r: f64) -> f64 {
    if r.is_finite() {
        r.abs().max(MIN_RESISTANCE)
    } else {
        MIN_RESISTANCE
    }
}

/// 稀疏度不重要（N ≤ 16），用稠密矩阵 + 部分主元 LU。
///
/// 未知量排布：前若干个是**节点电压**，其后是**电压源支路电流**。
#[derive(Debug, Clone)]
pub struct Mna<const N: usize> {
    y: [[f64; N]; N],
    rhs: [f64; N],
    /// 每个节点对地的 gmin（gmin 步进用）
    gmin: f64,
    /// **固定电位节点**（电源轨、输入源）：不是未知量，电压由外部给定。
    ///
    /// 好处：把"理想电压源节点"从方程组里消掉（省掉节点 + 支路两个未知量），
    /// 对 LU 的代价是**立方关系** —— 这条电路 12 → 7 个未知量，求解快 ~3 倍。
    fixed: [Option<f64>; N],
}

impl<const N: usize> Default for Mna<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Mna<N> {
    pub fn new() -> Self {
        Self {
            y: [[0.0; N]; N],
            rhs: [0.0; N],
            gmin: 0.0,
            fixed: [None; N],
        }
    }

    /// 清空矩阵（保留 gmin 设置）。
    pub fn clear(&mut self) {
        self.y = [[0.0; N]; N];
        self.rhs = [0.0; N];
        // fixed 不清：它属于拓扑/激励，每次 solve 前由调用方设置
    }

    /// 把一个节点固定到给定电位（电源轨、输入源）。`node == GND` 时忽略。
    pub fn fix_node(&mut self, node: usize, voltage: f64) {
        if node != GND && node < N {
            self.fixed[node] = Some(voltage);
        }
    }

    /// 该节点是否被固定
    #[inline]
    pub fn fixed_voltage(&self, node: usize) -> Option<f64> {
        if node == GND || node >= N {
            None
        } else {
            self.fixed[node]
        }
    }

    /// 每个节点到地的漏电导（SPICE 的 `gmin`，帮助牛顿收敛）。
    pub fn set_gmin(&mut self, g: f64) {
        self.gmin = g;
    }

    /// 当前 gmin
    pub fn gmin(&self) -> f64 {
        self.gmin
    }

    /// 导纳 `g` 接在节点 `a`–`b` 之间（`GND` 表示地）。
    pub fn conductance(&mut self, a: usize, b: usize, g: f64) {
        let va = self.fixed_voltage(a);
        let vb = self.fixed_voltage(b);
        match (va, vb) {
            // 两端都固定：不影响任何未知量
            (Some(_), Some(_)) => {}
            // 只有 a 固定：b 的方程里 `-g·v_a` 移到右边
            (Some(va), None) => {
                if b < N {
                    self.y[b][b] += g;
                    self.rhs[b] += g * va;
                }
            }
            (None, Some(vb)) => {
                if a < N {
                    self.y[a][a] += g;
                    self.rhs[a] += g * vb;
                }
            }
            (None, None) => {
                if a != GND && a < N {
                    self.y[a][a] += g;
                }
                if b != GND && b < N {
                    self.y[b][b] += g;
                }
                if a != GND && b != GND && a < N && b < N {
                    self.y[a][b] -= g;
                    self.y[b][a] -= g;
                }
            }
        }
    }

    /// 电阻。**低于 [`MIN_RESISTANCE`] 会被夹到下限**（0 Ω 会算出 ∞ 导纳 → NaN）。
    pub fn resistor(&mut self, a: usize, b: usize, r: f64) {
        self.conductance(a, b, 1.0 / floor_resistance(r));
    }

    /// 独立电流源：电流 `i` **从 a 经元件流向 b**（外部注入 a、流出 b）。
    pub fn current_source(&mut self, a: usize, b: usize, i: f64) {
        self.inject(a, -i);
        self.inject(b, i);
    }

    /// 线性化元件：导纳 `g` + 等效电流源 `i_eq`（电流**从 a 经元件流向 b**）。
    ///
    /// 这是 `I ≈ I₀ + g·(V−V₀)` 的伴随形式，`multiport()` 的数值版本最终也归到这里。
    pub fn stamp_lin(&mut self, a: usize, b: usize, g: f64, i_eq: f64) {
        self.conductance(a, b, g);
        self.current_source(a, b, i_eq);
    }

    /// 向节点注入电流（正 = 流入节点）。注入到固定节点上的电流由理想源吸收，忽略。
    pub fn inject(&mut self, node: usize, i: f64) {
        if node != GND && node < N && self.fixed[node].is_none() {
            self.rhs[node] += i;
        }
    }

    /// **多端口导纳矩阵**：`i_k = Σ_l M[k][l]·v_l`，其中 `v_k = V(ports[k].0) − V(ports[k].1)`，
    /// `i_k` 从 `ports[k].0` 经元件流向 `ports[k].1`。
    ///
    /// 固定节点（电源轨 / 输入）的处理与 [`Self::conductance`] **完全一致**：
    /// 固定节点的行不进矩阵；它的电压是已知的，所以 `M[k][l]·v_fixed` 移到 RHS。
    /// 地按"固定 0 V"处理。
    ///
    /// ⚠️ 这是耦合电感/变压器唯一的新装配入口，也是 P0（固定端雅可比重复计入）
    /// 最容易复发的地方 —— 由 `tests/mna.rs` 的"固定轨 vs 理想源"等价性测试守着。
    pub fn stamp_port_admittance(
        &mut self,
        ports: &[(usize, usize)],
        m: &[[f64; MAX_WINDINGS]; MAX_WINDINGS],
        n: usize,
    ) {
        let n = n.min(MAX_WINDINGS).min(ports.len());
        // 先把"哪些端子电位已知"算出来（避免边读 self 边改 self.y 的借用冲突）
        let mut known = [[None::<f64>; 2]; MAX_WINDINGS];
        for k in 0..n {
            for (t, node) in [(0, ports[k].0), (1, ports[k].1)] {
                known[k][t] = if node == GND {
                    Some(0.0)
                } else {
                    self.fixed_voltage(node)
                };
            }
        }
        for k in 0..n {
            for t in 0..2 {
                if known[k][t].is_some() {
                    continue; // 固定行 / 地：不出现在矩阵里
                }
                let (node_k, s_k) = if t == 0 {
                    (ports[k].0, 1.0)
                } else {
                    (ports[k].1, -1.0)
                };
                if node_k >= N {
                    continue;
                }
                for l in 0..n {
                    let mkl = m[k][l];
                    if mkl == 0.0 {
                        continue;
                    }
                    for u in 0..2 {
                        let (node_l, s_l) = if u == 0 {
                            (ports[l].0, 1.0)
                        } else {
                            (ports[l].1, -1.0)
                        };
                        let coef = s_k * s_l * mkl;
                        match known[l][u] {
                            // 固定列：把已知电压移到 RHS
                            Some(v) => self.rhs[node_k] -= coef * v,
                            None => {
                                if node_l < N {
                                    self.y[node_k][node_l] += coef;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// 电压源：支路未知量 `k` 上，`v(a) − v(b) = value`。
    pub fn voltage_source(&mut self, k: usize, a: usize, b: usize, value: f64) {
        // 支路方程
        if a != GND {
            self.y[k][a] += 1.0;
            self.y[a][k] += 1.0;
        }
        if b != GND {
            self.y[k][b] -= 1.0;
            self.y[b][k] -= 1.0;
        }
        self.rhs[k] += value;
    }

    /// 压控电压源（VCVS）：`v(a) − v(b) = gain·(v(c) − v(d)) + offset`。
    ///
    /// 运放的输出级就靠这个装进代数环（见 [`Netlist::opamp`]）。
    pub fn vcvs(
        &mut self,
        k: usize,
        a: usize,
        b: usize,
        c: usize,
        d: usize,
        gain: f64,
        offset: f64,
    ) {
        if a != GND {
            self.y[k][a] += 1.0;
            self.y[a][k] += 1.0;
        }
        if b != GND {
            self.y[k][b] -= 1.0;
            self.y[b][k] -= 1.0;
        }
        if c != GND {
            self.y[k][c] -= gain;
        }
        if d != GND {
            self.y[k][d] += gain;
        }
        self.rhs[k] += offset;
    }

    /// **通用多端非线性器件**。
    ///
    /// `nodes`：各端子的节点号（`GND` 表示地，其电压恒为 0 且不进矩阵）。
    /// `f`：给定各端子**实际电压**，返回**流入器件**的电流（每个端子一个，符号必须自洽）。
    ///
    /// 内部做数值雅可比 + 线性化：
    /// `I(V) ≈ I₀ + J·(V − V₀)` → 导纳 `J` + 等效电流源 `I₀ − J·V₀`。
    pub fn multiport<F>(&mut self, nodes: &[usize], v: &[f64], f: F)
    where
        F: Fn(&[f64]) -> Vec<f64>,
    {
        let n = nodes.len();
        let v0: Vec<f64> = nodes
            .iter()
            .map(|&node| if node == GND { 0.0 } else { v[node] })
            .collect();
        let i0 = f(&v0);

        // 数值雅可比：对每个端子电压中心差分
        let mut jac = vec![vec![0.0; n]; n];
        for j in 0..n {
            let h = 1e-7 * (1.0 + v0[j].abs());
            let mut vp = v0.clone();
            let mut vm = v0.clone();
            vp[j] += h;
            vm[j] -= h;
            let ip = f(&vp);
            let im = f(&vm);
            for i in 0..n {
                jac[i][j] = (ip[i] - im[i]) / (2.0 * h);
            }
        }

        // 导纳部分（固定节点的行/列不参与求解；其对未知量的耦合已含在下面的 i_eq 里）
        for i in 0..n {
            if self.fixed_voltage(nodes[i]).is_some() {
                continue;
            }
            for j in 0..n {
                let (ni, nj) = (nodes[i], nodes[j]);
                if ni != GND && nj != GND && ni < N && nj < N && self.fixed[nj].is_none() {
                    self.y[ni][nj] += jac[i][j];
                }
            }
        }

        // 等效电流源部分：i_eq = I₀ − J·V₀（从节点流向器件）
        //
        // **只减未知列**：固定节点的列不进 Y（上一段已跳过），若在这里减掉它，
        // 固定列的 `J·v0` 在 LHS 不存在、在 RHS 却成了常数误差电流 ——
        // 固定端接正偏结时（PNP 射极接 VCC）误差可达几十安，工作点会落到伪解上
        // （下游 Freedist 报告 P0，回归见 `tests/mna.rs::pnp_emitter_on_fixed_rail_matches_ngspice`）。
        for i in 0..n {
            let mut i_eq = i0[i];
            for j in 0..n {
                if nodes[j] != GND && self.fixed[nodes[j]].is_none() {
                    i_eq -= jac[i][j] * v0[j];
                }
            }
            self.inject(nodes[i], -i_eq);
        }
    }

    /// 三端非线性器件的**解析**装配（`multiport` 的解析版）。
    ///
    /// `jac[t][k]` 是第 `t` 个端电流对本端电压 `v(nodes[k])` 的偏导。
    /// 固定节点与地的处理与 `multiport` 一致：固定节点行不参与求解，
    /// 其对未知量的耦合已经含在等效电流源 `i_eq = i − J·v` 里。
    pub fn stamp_ports(
        &mut self,
        nodes: &[usize; 3],
        v_eval: [f64; 3],
        i: &[f64; 3],
        jac: &[[f64; 3]; 3],
    ) {
        let v0 = [
            if nodes[0] == GND { 0.0 } else { v_eval[0] },
            if nodes[1] == GND { 0.0 } else { v_eval[1] },
            if nodes[2] == GND { 0.0 } else { v_eval[2] },
        ];
        // 导纳部分
        for t in 0..3 {
            if self.fixed_voltage(nodes[t]).is_some() {
                continue;
            }
            for k in 0..3 {
                let (nt, nk) = (nodes[t], nodes[k]);
                if nt != GND && nk != GND && nt < N && nk < N && self.fixed[nk].is_none() {
                    self.y[nt][nk] += jac[t][k];
                }
            }
        }
        // 等效电流源：i_eq = i − J·v（从节点流向器件）
        // **只减未知列**（理由同 `multiport`：固定列的项不进 LHS，就不能出现在 RHS）。
        for t in 0..3 {
            let mut i_eq = i[t];
            for k in 0..3 {
                let nk = nodes[k];
                if nk != GND && self.fixed[nk].is_none() {
                    i_eq -= jac[t][k] * v0[k];
                }
            }
            self.inject(nodes[t], -i_eq);
        }
    }

    /// 把候选解 `x` 代回**当前装配好的**方程组，返回归一化残差
    /// `max_i |(Y·x − b)_i| / (atol + |b_i| + Σ_k |Y_ik·x_k|)`。
    ///
    /// 固定节点/未使用节点的行是全零（它们不参与求解），直接跳过。
    pub fn residual_norm(&self, x: &[f64; N], rows: usize) -> f64 {
        let rows = rows.clamp(1, N);
        let mut worst = 0.0f64;
        for i in 0..rows {
            let mut r = -self.rhs[i];
            let mut magnitude = self.rhs[i].abs();
            for k in 0..rows {
                let yik = self.y[i][k];
                if yik == 0.0 {
                    continue;
                }
                r += yik * x[k];
                magnitude += (yik * x[k]).abs();
            }
            if magnitude <= 0.0 {
                continue; // 空行
            }
            worst = worst.max(r.abs() / (1e-9 + magnitude));
        }
        worst
    }

    /// 解 `Y·x = rhs`（部分主元高斯消元）。
    ///
    /// 内层用切片 `zip` 而不是 `a[row][k]` 双重下标 —— 去掉边界检查后
    /// 实时路径的 LU 快 ~3 倍（这是 E43 里最有效的一处优化）。
    pub fn solve(&self) -> [f64; N] {
        self.solve_len(N)
    }

    /// 只对**前 `n` 个未知量**做消元。
    ///
    /// 生成器会把**固定电位节点**（电源轨、输入）排在所有未知量之后，
    /// 它们的行列全零 —— 交给通用 LU 只是白算。12 个未知量里 3 个是尸体，
    /// 砍掉后 LU 代价降到 `(9/12)³ ≈ 0.42`，即 **2.4 倍**（DEVLOG E57）。
    pub fn solve_len(&self, n: usize) -> [f64; N] {
        let n = n.clamp(1, N);
        #[allow(unused_mut)]
        let mut a = self.y;
        let mut b = self.rhs;
        self.eliminate(&mut a, &mut b, n);
        self.back_substitute(&a, &b, n)
    }

    /// **稀疏消元**：按 [`SolvePlan`] 的顺序，只碰非零元。
    ///
    /// 主元退化（`|a[k][k]|` 相对本行最大值太小）时返回 `None` —— 调用方退回稠密消元，
    /// 由那里的部分主元保证数值安全。这也是"固定顺序"能用的前提：宁可慢一次，不出伪解。
    ///
    /// 前提：`plan` 的稀疏模式必须**覆盖所有可能出现的非零元**（由
    /// [`element_nodes`] 从拓扑推出）。漏掉一个位置就会静默算错，所以
    /// `element_nodes` 不认识新元件时必须返回 `None`（→ 整个网表退回稠密）。
    pub fn solve_planned(&self, plan: &SolvePlan, n: usize) -> Option<[f64; N]> {
        let n = n.clamp(1, N);
        let mut a = self.y;
        let mut b = self.rhs;
        for step in &plan.steps {
            let k = step.k;
            if k >= n {
                continue;
            }
            let pivot = a[k][k];
            let mut rowmax = pivot.abs();
            for &j in &step.cols {
                let v = a[k][j].abs();
                if v > rowmax {
                    rowmax = v;
                }
            }
            if !(pivot.abs() > 1e-12) || pivot.abs() < rowmax * 1e-12 {
                return None;
            }
            let inv = 1.0 / pivot;
            // 主元行的**要用到的列**先抄到小缓冲里：每个消元步只抄 |cols| 个，
            // 而不是每个 (步, 行) 都整行拷贝（那是 N×8 字节，实测是大头）。
            let mut pv: [f64; N] = [0.0; N];
            let m = step.cols.len();
            for (idx, &j) in step.cols.iter().enumerate() {
                pv[idx] = a[k][j];
            }
            for &i in &step.rows {
                if i >= n {
                    continue;
                }
                let factor = a[i][k] * inv;
                if factor == 0.0 {
                    continue;
                }
                let row = &mut a[i];
                for idx in 0..m {
                    let j = step.cols[idx];
                    row[j] -= factor * pv[idx];
                }
                b[i] -= factor * b[k];
                row[k] = 0.0;
            }
        }
        // 回代：按逆序（每个主元的 cols 都是"之后才消的变量"）
        let mut x = [0.0; N];
        for step in plan.steps.iter().rev() {
            let k = step.k;
            if k >= n {
                continue;
            }
            let pivot = a[k][k];
            if pivot.abs() < 1e-300 {
                continue;
            }
            let mut sum = b[k];
            for &j in &step.cols {
                sum -= a[k][j] * x[j];
            }
            x[k] = sum / pivot;
        }
        for (node, fx) in self.fixed.iter().enumerate() {
            if let Some(v) = fx {
                x[node] = *v;
            }
        }
        Some(x)
    }

    fn eliminate(&self, a: &mut [[f64; N]; N], b: &mut [f64; N], n: usize) {
        for col in 0..n {
            // 选主元：MNA 矩阵天然对角占优，**对角线够大就跳过搜索**（省掉 66 次比较和行交换）；
            // 只有对角线偏小（病态）时才做部分主元，保证数值安全。
            let mut pivot = a[col][col];
            if pivot.abs() < 1e-12 {
                let mut best = col;
                let mut best_abs = pivot.abs();
                for row in (col + 1)..n {
                    let v = a[row][col].abs();
                    if v > best_abs {
                        best_abs = v;
                        best = row;
                    }
                }
                if best_abs < 1e-300 {
                    continue; // 奇异：该未知量留 0
                }
                if best != col {
                    a.swap(col, best);
                    b.swap(col, best);
                    pivot = a[col][col];
                }
            }
            let inv_pivot = 1.0 / pivot;
            let (head, tail) = a.split_at_mut(col + 1);
            let pivot_row = &head[col];
            for (offset, row) in tail.iter_mut().enumerate() {
                let j = col + 1 + offset;
                if j >= n {
                    break;
                }
                let factor = row[col] * inv_pivot;
                if factor == 0.0 {
                    continue;
                }
                let (row_lo, row_hi) = row.split_at_mut(col);
                let (piv_lo, piv_hi) = pivot_row.split_at(col);
                let _ = (row_lo, piv_lo);
                let upto = n - col;
                for (r, p) in row_hi[..upto].iter_mut().zip(piv_hi[..upto].iter()) {
                    *r -= factor * p;
                }
                b[j] -= factor * b[col];
            }
        }
    }

    fn back_substitute(&self, a: &[[f64; N]; N], b: &[f64; N], n: usize) -> [f64; N] {
        let mut x = [0.0; N];
        for row in (0..n).rev() {
            if a[row][row].abs() < 1e-300 {
                continue;
            }
            let mut sum = b[row];
            for (k, xv) in x.iter().enumerate().take(n).skip(row + 1) {
                sum -= a[row][k] * xv;
            }
            x[row] = sum / a[row][row];
        }
        // 固定节点即使被后续回代覆盖也强制回填
        for (node, fx) in self.fixed.iter().enumerate() {
            if let Some(v) = fx {
                x[node] = *v;
            }
        }
        x
    }
}

/// 电路里的一个元件（拓扑 + 型号）。
#[derive(Debug, Clone)]
pub enum Element {
    /// 非线性单口
    Diode { model: Diode, a: usize, k: usize },
    /// 三端 BJT（`npn = false` 时按 PNP 处理：电压取反、电流取反）
    Bjt {
        model: Bjt,
        /// 预计算常量（E83：避免每次 `exp` 前做 `ln`）
        consts: BjtConsts,
        npn: bool,
        c: usize,
        b: usize,
        e: usize,
        /// 上一拍的结电荷 `[Qbe, Qbc]`（库仑，NPN 归一化空间）—— 位移电流用
        q: [f64; 2],
        /// 上一轮迭代的结电压 `[vbe, vbc]`（NPN 归一化空间）—— 结电压限幅（`pnjlim`）用。
        /// `stamp` 只有 `&self`，所以用 `Cell`（E85）
        lim: core::cell::Cell<[f64; 2]>,
        /// 内层牛顿的上一轮解 `[vb, vc]`（热启动，E88）。同样用 `Cell`
        inner: core::cell::Cell<[f64; 2]>,
        /// 上一轮 `stamp` 在**限幅后的结电压**上算出的结电荷 `[Qbe, Qbc]`。
        /// 收敛后的 `commit` 若发现装配点与提交点重合（绝大多数拍），直接复用 ——
        /// 每拍省掉一次完整的 BJT 求值（≈ 250 ns，占实时路径 18%，E90）
        q_stamp: core::cell::Cell<[f64; 2]>,
    },
    /// JFET（N 沟道）
    Jfet {
        model: Jfet,
        d: usize,
        g: usize,
        s: usize,
    },
    /// MOSFET（N 沟道；体二极管请另外用 `Diode` 接上）
    Mosfet {
        model: Nmos,
        d: usize,
        g: usize,
        s: usize,
    },
    /// 电阻
    Resistor { a: usize, b: usize, r: f64 },
    /// 电容（后向欧拉伴随模型）
    Capacitor {
        a: usize,
        b: usize,
        c: f64,
        v_prev: f64,
    },
    /// 电感（后向欧拉伴随模型；ngspice 的 `L` 是**理想**电感，没有磁芯模型）。
    ///
    /// 模型 = 理想电感 **串联绕线电阻** `rdc`（真实绕组本来就有 DCR）：
    ///
    /// ```text
    /// v = rdc·i + L·di/dt
    /// BE: i_n = g·v_n + h ，g = 1/(rdc + L/dt)，h = g·(L/dt)·i_{n-1}
    /// DC: 电感退化成 rdc（g = 1/rdc，h = 0）
    /// ```
    ///
    /// 为什么带 `rdc`：理想 L 在 DC 是**短路**，会和节点合并/理想源一起把矩阵搞奇异；
    /// `floor_resistance` 把 0 夹到 1 mΩ（与电位器端点同一个约定），所以 `rdc = 0`
    /// 不会炸，但会牺牲条件数 —— 导入阶段应当提示用户写真实 DCR。
    Inductor {
        a: usize,
        b: usize,
        /// 电感量（H）
        l: f64,
        /// 绕线电阻（Ω）
        rdc: f64,
        /// 上一拍的电流（A），流向 `a → b`
        i_prev: f64,
    },
    /// **耦合电感 / 变压器**（2..=[`MAX_WINDINGS`] 个绕组，后向欧拉伴生模型）。
    ///
    /// 模型：`v = R·i + L·di/dt`，`R = diag(rdc)`，`L` 是完整电感矩阵
    /// （对角是自感，非对角是互感 `M_ij = k_ij·√(L_i·L_j)`）。
    ///
    /// ```text
    /// BE:  i_n = M·v_n + H·i_{n-1} ,  M = (R + L/dt)^{-1} ,  H = M·(L/dt)
    /// DC:  每个绕组退化成自己的 rdc（理想 L 在 DC 是短路）
    /// ```
    ///
    /// 与 [`Element::Inductor`] 一样**不占未知量**：矩阵装配走
    /// [`Mna::stamp_port_admittance`]，历史电流作为电流源注入。
    ///
    /// 为什么用"完整 L 矩阵 + 求逆"而不是支路方程/理想变压器：不引入新未知量
    /// （`solve_len` 是稠密 O(n³)），也不需要 `k = 1`（那会让 L 矩阵奇异）。
    CoupledInductors {
        /// 每个绕组的 `(节点a, 节点b)`；电流流向 `a → b`
        ports: [(usize, usize); MAX_WINDINGS],
        /// 绕组数（2..=MAX_WINDINGS）
        n: usize,
        /// 完整电感矩阵（H，对称正定）
        l: [[f64; MAX_WINDINGS]; MAX_WINDINGS],
        /// 每个绕组的绕线电阻（Ω）
        rdc: [f64; MAX_WINDINGS],
        /// 上一拍每个绕组的电流（A，`a → b`）
        i_prev: [f64; MAX_WINDINGS],
        /// `M`/`H` 的 dt 缓存（`dt` 只在子步进/采样率变化时改，正常音频恒等）
        cache_dt: core::cell::Cell<f64>,
        /// `M = (R + L/dt)^{-1}`
        m: core::cell::Cell<[[f64; MAX_WINDINGS]; MAX_WINDINGS]>,
        /// `H = M·(L/dt)`
        h: core::cell::Cell<[[f64; MAX_WINDINGS]; MAX_WINDINGS]>,
    },
    /// **电子三极管**（屏 / 栅 / 阴三端，Koren 模型；见 `devices/triode.rs`）。
    ///
    /// 非线性部分走 [`Mna::stamp_ports`]（解析雅可比：`gm = ∂Ip/∂Vg`、`gp = ∂Ip/∂Va`），
    /// 极间电容 `CCG / CGP / CCP` 用**本元素自己的历史电压**做后向欧拉伴生模型
    /// （`CGP` 的米勒效应是共阴级高频滚降的主因）。
    Triode {
        model: crate::devices::Triode,
        p: usize,
        g: usize,
        k: usize,
        /// 极间电容的上一拍电压 `[v(p,g), v(g,k), v(p,k)]`
        cap_v: [f64; 3],
    },
    /// 运放（单极点宏模型；`branch` 是输出电压源支路）
    OpAmp {
        model: OpAmpModel,
        state: OpAmpState,
        p: usize,
        m: usize,
        out: usize,
        branch: usize,
        /// 直流求解时输出已饱和 → 钉在这个电压上（`None` = 正常）
        pin: Option<f64>,
    },
}

/// `M = (R + L/dt)^{-1}` 与 `H = M·(L/dt)`，按 `dt` 缓存（只有子步进/采样率变化才重算）。
///
/// **计算顺序很关键**：直接求 `(R + L/dt)^{-1}` 会踩灾难性抵消 ——
/// 矩阵元素量级是 `L/dt`（例如 1 H / 5 µs = 2·10⁵），而 `H = M·(L/dt)` 的结果
/// 几乎就是单位矩阵（≈ I − dt·L⁻¹R），有效数字被吃光，稳态复现误差 ~1e-4
/// （实测：固定端 vs 理想源的等价性测试里表现为 1 mV 级的漂移）。
///
/// 所以换成"先求 L⁻¹"的等价形式（两者都是 n×n、量级 O(1)）：
///
/// ```text
/// Li = L⁻¹
/// H  = (I + dt·Li·R)⁻¹        // ≈ I − dt·Li·R，条件数接近 1
/// M  = H·(dt·Li)
/// ```
///
/// 单绕组时退化成 `H = L/(L + dt·rdc)`、`M = dt/(L + dt·rdc)`，与 M1 的公式一致。
///
/// `L` 奇异（例如 `k = 1`）时退回**逐绕组独立**的近似 —— 绝不返回 NaN。
/// 但那是"错得不明显"的降级，所以 `rustomp-import` 在 codegen 阶段就校验 `L` 正定。
fn coupled_matrices(
    l: &[[f64; MAX_WINDINGS]; MAX_WINDINGS],
    rdc: &[f64; MAX_WINDINGS],
    n: usize,
    cache_dt: &core::cell::Cell<f64>,
    m_cell: &core::cell::Cell<[[f64; MAX_WINDINGS]; MAX_WINDINGS]>,
    h_cell: &core::cell::Cell<[[f64; MAX_WINDINGS]; MAX_WINDINGS]>,
    dt: f64,
) -> (
    [[f64; MAX_WINDINGS]; MAX_WINDINGS],
    [[f64; MAX_WINDINGS]; MAX_WINDINGS],
) {
    if cache_dt.get() == dt {
        return (m_cell.get(), h_cell.get());
    }
    let n = n.min(MAX_WINDINGS);
    // Li = L⁻¹；奇异时退回逐绕组独立（对角）
    let li = invert_n(*l, n).unwrap_or_else(|| {
        let mut d = [[0.0; MAX_WINDINGS]; MAX_WINDINGS];
        for k in 0..n {
            d[k][k] = if l[k][k] != 0.0 { 1.0 / l[k][k] } else { 0.0 };
        }
        d
    });
    // H = (I + dt·Li·R)⁻¹（R 是对角阵，所以是给第 j 列乘 rdc[j]）
    let mut a = [[0.0; MAX_WINDINGS]; MAX_WINDINGS];
    for i in 0..n {
        for j in 0..n {
            a[i][j] = dt * li[i][j] * floor_resistance(rdc[j]);
        }
        a[i][i] += 1.0;
    }
    let h = invert_n(a, n).unwrap_or_else(|| {
        // (I + 小量)⁻¹ 一般不会失败；真失败就退回对角
        let mut d = [[0.0; MAX_WINDINGS]; MAX_WINDINGS];
        for k in 0..n {
            d[k][k] = 1.0 / (1.0 + dt * li[k][k] * floor_resistance(rdc[k]));
        }
        d
    });
    // M = H·(dt·Li)
    let mut m = [[0.0; MAX_WINDINGS]; MAX_WINDINGS];
    for i in 0..n {
        for j in 0..n {
            let mut acc = 0.0;
            for t in 0..n {
                acc += h[i][t] * dt * li[t][j];
            }
            m[i][j] = acc;
        }
    }
    cache_dt.set(dt);
    m_cell.set(m);
    h_cell.set(h);
    (m, h)
}

/// 三端节点的固定数组（`stamp_ports` 需要 `[usize; 3]`）。
#[inline]
fn p_nodes(p: usize, g: usize, k: usize) -> [usize; 3] {
    [p, g, k]
}

/// **元素自带状态**的电容伴生模型（后向欧拉）：`i = (C/dt)·(v − v_prev)`。
///
/// DC 时电容开路（不装配）；`commit` 里用当拍解记录 `v_prev`。
#[inline]
fn stamp_local_cap<const N: usize>(
    sys: &mut Mna<N>,
    a: usize,
    b: usize,
    c: f64,
    v_prev: f64,
    dt: f64,
    dc: bool,
) {
    if dc || dt <= 0.0 || c <= 0.0 {
        return;
    }
    let g = c / dt;
    sys.conductance(a, b, g);
    sys.current_source(a, b, -g * v_prev);
}

impl Element {
    /// 在**当前牛顿迭代点** `v` 上装配伴随模型。
    ///
    /// `dc = true` 时运放按**连续极限**装配（增益 `A0`、无离散极点），这样
    /// 解出的就是真正的工作点；`dc = false` 时按离散更新式（含 `v_out_prev`）。
    pub fn stamp<const N: usize>(&self, sys: &mut Mna<N>, v: &[f64], dt: f64, dc: bool) {
        // ---- BJT：解析雅可比 + 结电荷位移电流（E83）----
        // 旧实现走 `multiport`：一次迭代要 7 次模型求值（基值 + 6 个差分探针），
        // 每次还要解 `Rb/Re/Rc` 的内层牛顿 —— 实测 26 µs/次迭代。
        // 现在一次求值就拿到电流、电荷**和**解析雅可比。
        // 其余元件仍是 `match *self`（Element 可 Copy），所以这里提前返回。
        if let Element::Bjt {
            model,
            consts,
            npn,
            c,
            b,
            e,
            q,
            lim,
            inner,
            q_stamp,
        } = self
        {
            let (qbe_prev, qbc_prev) = (q[0], q[1]);
            let dt_eff = if dc || dt <= 0.0 { 0.0 } else { dt };
            let s = if *npn { 1.0 } else { -1.0 };
            let (vb, vc, ve) = (v[*b], v[*c], v[*e]);
            let (vbe_raw, vbc_raw) = (s * (vb - ve), s * (vb - vc));
            // **结电压限幅**（SPICE 的 `pnjlim`，E85）：迭代中结电压一次跳得比 2·N·VT 还多时，
            // 把这一步压到 `vold + N·VT·ln(1+Δ/VT)`。E82 时试过、失败 —— 那是**数值差分雅可比**
            // 被限幅夹平（导数→0）导致假收敛；现在雅可比是解析的（在限幅点求导），
            // 限幅只改"求值点"、不改导数来源，牛顿仍能往外走。
            let (vcrit_e, vcrit_c) = model.vcrit();
            let (vt_e, vt_c) = (
                model.nf * crate::devices::diode::VT,
                model.nr * crate::devices::diode::VT,
            );
            let lim_prev = lim.get();
            let vbe = Bjt::pnjlim(vbe_raw, lim_prev[0], vt_e, vcrit_e);
            let vbc = Bjt::pnjlim(vbc_raw, lim_prev[1], vt_c, vcrit_c);
            lim.set([vbe, vbc]);
            let (ev, inner_new) =
                model.eval_from(consts, vbe, vbc, dt_eff > 0.0, Some(inner.get()));
            inner.set(inner_new);
            q_stamp.set([ev.qbe, ev.qbc]);

            // 端电流（流入器件）：DC 部分 + 结电荷的位移电流
            let mut ic = s * ev.ic;
            let mut ib = s * ev.ib;
            if dt_eff > 0.0 {
                let i_be = s * (ev.qbe - qbe_prev) / dt_eff;
                let i_bc = s * (ev.qbc - qbc_prev) / dt_eff;
                ic -= i_bc;
                ib += i_be + i_bc;
            }
            let ie = -(ic + ib);

            // 雅可比（∂i/∂v，对端电压）。注意 PNP 的 s²=1，导数与 NPN 相同。
            let (dic_be, dic_bc) = (ev.dic_dvbe, ev.dic_dvbc);
            let (dib_be, dib_bc) = (ev.dib_dvbe, ev.dib_dvbc);
            // 位移电流对端电压的导数（dq/dv / dt）
            let (dcap_be, dcap_bc, dcapc_be, dcapc_bc) = if dt_eff > 0.0 {
                (
                    ev.dqbe_dvbe / dt_eff,
                    ev.dqbe_dvbc / dt_eff,
                    ev.dqbc_dvbe / dt_eff,
                    ev.dqbc_dvbc / dt_eff,
                )
            } else {
                (0.0, 0.0, 0.0, 0.0)
            };
            // 节点电压 → 结电压：vbe = s(vb−ve)，vbc = s(vb−vc)
            // ∂/∂vb = ∂/∂vbe + ∂/∂vbc；∂/∂ve = −∂/∂vbe；∂/∂vc = −∂/∂vbc
            let mut jac = [[0.0f64; 3]; 3]; // [terminal][v: c, b, e]
            let cols = |d_be: f64, d_bc: f64| -> [f64; 3] {
                [-(d_bc), d_be + d_bc, -(d_be)] // (c, b, e)
            };
            // 集电极：ic = ict − ibc − i_bc
            let jc = cols(dic_be, dic_bc);
            let jbc = cols(dcapc_be, dcapc_bc); // ∂i_bc/∂v
            for k in 0..3 {
                jac[0][k] = jc[k] - jbc[k];
            }
            // 基极：ib = ibe + ibc + i_be + i_bc
            let jb = cols(dib_be, dib_bc);
            let jbe = cols(dcap_be, dcap_bc);
            for k in 0..3 {
                jac[1][k] = jb[k] + jbe[k] + jbc[k];
            }
            // 射极：电流守恒
            for k in 0..3 {
                jac[2][k] = -(jac[0][k] + jac[1][k]);
            }
            // 与限幅点一致的节点电压（以射极为基准；只影响线性化点，不影响物理）
            let v_eval = [ve + s * (vbe - vbc), ve + s * vbe, ve];
            sys.stamp_ports(&[*c, *b, *e], v_eval, &[ic, ib, ie], &jac);
            return;
        }
        match *self {
            // 上面已提前返回（BJT 带自己的电荷状态）
            Element::Bjt { .. } => unreachable!("BJT 在上面单独处理"),
            Element::Diode { model, a, k } => {
                // **解析雅可比**（实时路径的主力）：`current_and_conductance` 已含 Rs 的内层迭代，
                // 比通用的数值差分少 2 次模型调用。
                let va = if a == GND { 0.0 } else { v[a] };
                let vk = if k == GND { 0.0 } else { v[k] };
                let vl = va - vk;
                let (i, g) = model.current_and_conductance(vl);
                sys.stamp_lin(a, k, g, i - g * vl);
            }
            Element::Jfet { model, d, g, s } => {
                sys.multiport(&[d, g, s], v, |vv| {
                    let (vd, vg, vs) = (vv[0], vv[1], vv[2]);
                    let id = model.drain_current(vg - vs, vd - vs);
                    // 栅极电流按 0（<nA，可忽略）
                    vec![id, 0.0, -id]
                });
            }
            Element::Mosfet { model, d, g, s } => {
                sys.multiport(&[d, g, s], v, |vv| {
                    let (vd, vg, vs) = (vv[0], vv[1], vv[2]);
                    let id = model.drain_current(vg - vs, vd - vs);
                    vec![id, 0.0, -id]
                });
            }
            Element::Triode {
                model,
                p,
                g,
                k,
                cap_v,
            } => {
                let vp = if p == GND { 0.0 } else { v[p] };
                let vg = if g == GND { 0.0 } else { v[g] };
                let vk = if k == GND { 0.0 } else { v[k] };
                let ev = model.plate(vp - vk, vg - vk);
                let (ig, gg) = model.grid(vg - vk);
                let ik = -(ev.ip + ig);
                // jac[端][电压]：屏、栅、阴三行（阴 = 负的其余两行，保证 KCL）
                let jac = [
                    [ev.gp, ev.gm, -(ev.gp + ev.gm)],
                    [0.0, gg, -gg],
                    [-(ev.gp), -(ev.gm + gg), ev.gp + ev.gm + gg],
                ];
                sys.stamp_ports(&p_nodes(p, g, k), [vp, vg, vk], &[ev.ip, ig, ik], &jac);
                // 极间电容（伴生模型；DC 时开路）
                stamp_local_cap(sys, p, g, model.cgp, cap_v[0], dt, dc);
                stamp_local_cap(sys, g, k, model.ccg, cap_v[1], dt, dc);
                stamp_local_cap(sys, p, k, model.ccp, cap_v[2], dt, dc);
            }
            Element::Resistor { a, b, r } => sys.resistor(a, b, r),
            Element::Capacitor { a, b, c, v_prev } => {
                // **直流时电容开路**（不装配）。
                // 若按 `g = C/dt` 把 dt 当 1 s 处理，1 µF 就变成 1 MΩ 的对地电阻，
                // 输出会经隔直电容漏到音量电位器上（实测让工作点偏 41 mV）。
                if dc || dt <= 0.0 {
                    return;
                }
                // 瞬态：后向欧拉 i = (C/dt)·(v − v_prev) → 导纳 g + 电流源 −g·v_prev
                let g = c / dt;
                sys.conductance(a, b, g);
                sys.current_source(a, b, -g * v_prev);
            }
            Element::Inductor {
                a,
                b,
                l,
                rdc,
                i_prev,
            } => {
                // DC：电感就是它的绕线电阻（理想 L 在 DC 是短路 → 矩阵奇异）
                let r = floor_resistance(rdc);
                if dc || dt <= 0.0 {
                    sys.resistor(a, b, r);
                    return;
                }
                // 后向欧拉（L 稳定，不会像显式格式那样振铃）：
                //   i_n = g·v_n + h,  g = 1/(rdc + L/dt),  h = g·(L/dt)·i_{n-1}
                let l = l.max(0.0);
                let g = 1.0 / (r + l / dt);
                let h = g * (l / dt) * i_prev;
                sys.stamp_lin(a, b, g, h);
            }
            Element::CoupledInductors {
                ref ports,
                n,
                ref rdc,
                i_prev,
                ref l,
                ref cache_dt,
                m: ref m_cell,
                h: ref h_cell,
            } => {
                let n = n.min(MAX_WINDINGS);
                // DC：每个绕组就是它的绕线电阻（互相之间没有直流通路）
                if dc || dt <= 0.0 {
                    for k in 0..n {
                        sys.resistor(ports[k].0, ports[k].1, floor_resistance(rdc[k]));
                    }
                    return;
                }
                let (m, h) = coupled_matrices(l, rdc, n, cache_dt, m_cell, h_cell, dt);
                // 历史电流：h_k = Σ_l H[k][l]·i_prev[l]
                let mut hs = [0.0f64; MAX_WINDINGS];
                for k in 0..n {
                    for j in 0..n {
                        hs[k] += h[k][j] * i_prev[j];
                    }
                }
                sys.stamp_port_admittance(&ports[..n], &m, n);
                for k in 0..n {
                    sys.current_source(ports[k].0, ports[k].1, hs[k]);
                }
            }
            Element::OpAmp {
                model,
                state,
                p,
                m,
                out,
                branch,
                pin,
            } => {
                // `pin` 只属于直流工作点：瞬态时一律按离散更新式走
                if let (true, Some(v_pin)) = (dc, pin) {
                    // 已饱和：输出钉在限幅上（相当于理想电压源）
                    sys.voltage_source(branch, out, GND, v_pin);
                } else if dc {
                    // 直流极限：v_out = A0·(v+ − v−)
                    sys.vcvs(branch, out, GND, p, m, model.p.a0, 0.0);
                } else {
                    // 瞬态：v_out = a·v_out_prev + b·(v+ − v−) —— 线性，直接进代数环
                    sys.vcvs(branch, out, GND, p, m, model.b, model.a * state.v_out);
                }
            }
        }
    }

    /// 是否是（牛顿迭代中需要重装配的）非线性元件。
    pub fn is_nonlinear(&self) -> bool {
        matches!(
            self,
            Element::Diode { .. }
                | Element::Bjt { .. }
                | Element::Jfet { .. }
                | Element::Mosfet { .. }
                | Element::Triode { .. }
        )
    }

    /// 收敛后提交状态（电容 `v_prev`、运放输出）。
    ///
    /// `dc = true` 时**不应用压摆率限制** —— 直流工作点没有"每步最多变化多少"的概念。
    /// （踩过：`solve_dc` 用 dt=1 提交，运放状态被压摆率钳到 `SR/fs`，于是第一拍带着
    /// 错误的初始偏移，凭空多出一个瞬态。）
    pub fn commit(&mut self, v: &[f64], dt: f64, dc: bool) {
        match self {
            Element::Capacitor { a, b, v_prev, .. } => {
                let va = if *a == GND { 0.0 } else { v[*a] };
                let vb = if *b == GND { 0.0 } else { v[*b] };
                *v_prev = va - vb;
            }
            // 耦合电感：i_k = Σ_l M[k][l]·v_l + Σ_l H[k][l]·i_prev[l]
            Element::CoupledInductors {
                ports,
                n,
                rdc,
                i_prev,
                l,
                cache_dt,
                m: m_cell,
                h: h_cell,
            } => {
                let n = (*n).min(MAX_WINDINGS);
                let vp: [f64; MAX_WINDINGS] = core::array::from_fn(|k| {
                    if k >= n {
                        return 0.0;
                    }
                    let (a, b) = ports[k];
                    let va = if a == GND { 0.0 } else { v[a] };
                    let vb = if b == GND { 0.0 } else { v[b] };
                    va - vb
                });
                let mut next = [0.0f64; MAX_WINDINGS];
                if dc || dt <= 0.0 {
                    for k in 0..n {
                        next[k] = vp[k] / floor_resistance(rdc[k]);
                    }
                } else {
                    let (m, h) = coupled_matrices(l, rdc, n, cache_dt, m_cell, h_cell, dt);
                    for k in 0..n {
                        let mut acc = 0.0;
                        for j in 0..n {
                            acc += m[k][j] * vp[j] + h[k][j] * i_prev[j];
                        }
                        next[k] = acc;
                    }
                }
                *i_prev = next;
            }
            // 三极管：极间电容的历史电压（DC 也记录 —— 首拍直接进入稳态）
            Element::Triode { p, g, k, cap_v, .. } => {
                let vp = if *p == GND { 0.0 } else { v[*p] };
                let vg = if *g == GND { 0.0 } else { v[*g] };
                let vk = if *k == GND { 0.0 } else { v[*k] };
                *cap_v = [vp - vg, vg - vk, vp - vk];
            }
            // 电感状态：用**提交点的电压**反算这一拍的电流（与装配时的 g/h 同一套公式）
            Element::Inductor {
                a,
                b,
                l,
                rdc,
                i_prev,
            } => {
                let va = if *a == GND { 0.0 } else { v[*a] };
                let vb = if *b == GND { 0.0 } else { v[*b] };
                let r = floor_resistance(*rdc);
                let l = (*l).max(0.0);
                *i_prev = if dc || dt <= 0.0 {
                    // DC：L 就是 rdc，电流直接由电压算出（**复位后的首拍靠它**）
                    (va - vb) / r
                } else {
                    let g = 1.0 / (r + l / dt);
                    g * (va - vb) + g * (l / dt) * *i_prev
                };
            }
            Element::Bjt {
                model,
                consts,
                npn,
                c,
                b,
                e,
                q,
                lim,
                inner,
                q_stamp,
                ..
            } => {
                let s = if *npn { 1.0 } else { -1.0 };
                let (vc, vb, ve) = (v[*c], v[*b], v[*e]);
                let (vbe, vbc) = (s * (vb - ve), s * (vb - vc));
                // **装配点就是提交点**（最后一轮 `stamp` 正好落在最终解上，除非被
                // pnjlim 限幅过）→ 电荷直接复用，省掉一次完整求值（E90）。
                if lim.get() == [vbe, vbc] {
                    *q = q_stamp.get();
                } else {
                    let (ev, inner_new) =
                        model.eval_from(consts, vbe, vbc, true, Some(inner.get()));
                    *q = [ev.qbe, ev.qbc];
                    inner.set(inner_new);
                    lim.set([vbe, vbc]);
                    q_stamp.set([ev.qbe, ev.qbc]);
                }
            }
            Element::OpAmp {
                model, state, out, ..
            } => {
                let raw = if *out == GND { 0.0 } else { v[*out] };
                state.v_out = if dc {
                    model.p.clamp_out(raw) // 直流：只钳摆幅，不限摆率
                } else {
                    model.post(state.v_out, raw) // 瞬态：压摆率 + 摆幅
                };
            }
            _ => {}
        }
    }

    /// 运放实例（链式 builder 用）
    pub fn opamp(model: OpAmpModel, p: usize, m: usize, out: usize, branch: usize) -> Self {
        Element::OpAmp {
            model,
            state: OpAmpState::at(0.0),
            p,
            m,
            out,
            branch,
            pin: None,
        }
    }
}

/// 固定节点（输入/电源轨）单拍电压变化超过它 → 拆子步（V）。
///
/// 实测边界：0.175 V 阶跃在 192 kHz（dt≈5.2 µs）下牛顿发散、0.17 V 收敛；
/// 这里留 1.7× 余量。正常音频（正弦/吉他）每拍变化远小于它，走快速路径。
pub const SUBSTEP_DELTA: f64 = 0.1;
/// 单拍最多拆几步（8 步 = dt/8，192 kHz 下 ≈0.65 µs）。
pub const MAX_SUBSTEPS: usize = 8;
/// 连续「DC 恢复」多少拍后强制 reset（防止极端输入下无限恢复）。
pub const MAX_FAIL_STREAK: usize = 8;

// ---------------------------------------------------------------- 稀疏 LU（E109）

/// **稀疏消元的最低未知量数**：低于它直接稠密。
///
/// 实测（本项目真实电路，48 kHz 单核、A/B 交替 5 次取最小、噪声带 ±1%）：
/// n=6 稀疏快 1.08×、n=10 快 1.13–1.17×、n=15 快 1.16× —— 收益在 n≈8 之后
/// 才稳定出噪声带，所以门槛取 8（n≤7 的电路 LU 本来就只有百数量级乘加）。
pub const SPARSE_MIN_UNKNOWNS: usize = 8;

/// **符号分解的估算代价比上限**：`Σ(每步 |rows|×|cols|) / (n³/3)`。
///
/// 超过它说明 fill-in 太密（例如器件把很多节点两两连起来），稀疏反而更慢。
/// 本项目 5 个插件的实测代价比是 0.02–0.10（远低于上限）；合成"密集耦合"拓扑会到 0.4+。
pub const SPARSE_MAX_COST_RATIO: f64 = 0.20;

/// 稀疏 LU 的一步：主元 `k`、要消的行、主元行的非零列（都按原矩阵下标）。
#[derive(Debug, Clone)]
pub struct PlanStep {
    pub k: usize,
    pub rows: Vec<usize>,
    pub cols: Vec<usize>,
}

/// **符号预分解**：消元顺序 + 每步的稀疏行/列。
///
/// 电路拓扑固定 ⇒ 矩阵的稀疏模式固定 ⇒ 这个计划只算一次，之后数值阶段只做
/// "主元行 × 要消的行"的乘加，跳掉大量零元。顺序用**最小度**（每步选活节点里
/// 度数最小的），过程中把 fill-in 也记进模式。
#[derive(Debug, Clone, Default)]
pub struct SolvePlan {
    pub steps: Vec<PlanStep>,
}

impl SolvePlan {
    /// 从元件拓扑构造。遇到 [`element_nodes`] 不认识的元件类型返回 `None`
    /// （调用方退回稠密 —— 宁可慢，不算错）。
    ///
    /// `excluded` 是**没有方程的行**：地（下标 0）由内部排除，这里传固定电位节点
    /// （电源轨 / 输入源）。生成器把这些节点排在未知量**之后**，正常不会进来；
    /// 但手写网表可能把它们放在中间 —— 排除掉才不会撞上"零主元"。
    pub fn from_elems<const N: usize>(
        elems: &[Element],
        n: usize,
        excluded: &[usize],
    ) -> Option<Self> {
        let n = n.min(N);
        if n == 0 {
            return None;
        }
        let mut pat = vec![vec![false; n]; n];
        for e in elems {
            let nodes = element_nodes::<N>(e)?;
            for i in 0..nodes.len() {
                for j in (i + 1)..nodes.len() {
                    let (a, b) = (nodes[i], nodes[j]);
                    if a < n && b < n {
                        pat[a][b] = true;
                        pat[b][a] = true;
                    }
                }
            }
        }
        // 0 号是地、`excluded` 是固定电位节点：都没有方程（行列全零），
        // 稠密实现靠 `best_abs < 1e-300 → continue` 跳过，稀疏计划直接排除它们。
        let mut alive: Vec<usize> = (1..n).filter(|i| !excluded.contains(i)).collect();
        let mut steps = Vec::with_capacity(n);
        while !alive.is_empty() {
            let mut best = alive[0];
            let mut best_deg = usize::MAX;
            for &i in &alive {
                let mut d = 0usize;
                for &j in &alive {
                    if j != i && pat[i][j] {
                        d += 1;
                    }
                }
                if d < best_deg {
                    best_deg = d;
                    best = i;
                }
            }
            let k = best;
            let rows: Vec<usize> = alive
                .iter()
                .copied()
                .filter(|&i| i != k && pat[i][k])
                .collect();
            let cols: Vec<usize> = alive
                .iter()
                .copied()
                .filter(|&j| j != k && pat[k][j])
                .collect();
            for &i in &rows {
                for &j in &cols {
                    pat[i][j] = true;
                }
            }
            steps.push(PlanStep { k, rows, cols });
            alive.retain(|&x| x != k);
        }
        Some(Self { steps })
    }

    /// 估算的浮点运算比：稀疏消元 / 稠密消元（`n³/3`）。
    pub fn cost_ratio(&self, n: usize) -> f64 {
        if n == 0 {
            return f64::INFINITY;
        }
        let ops: usize = self
            .steps
            .iter()
            .map(|st| st.rows.len() * st.cols.len())
            .sum();
        ops as f64 / ((n * n * n) as f64 / 3.0)
    }

    /// 是否值得走稀疏：**未知量够多**（≥ [`SPARSE_MIN_UNKNOWNS`]）且**fill-in 够稀**
    /// （估算代价比 ≤ [`SPARSE_MAX_COST_RATIO`]）。两个判据都只看拓扑，建计划时算一次。
    pub fn worth_it(&self, n: usize) -> bool {
        n >= SPARSE_MIN_UNKNOWNS && self.cost_ratio(n) <= SPARSE_MAX_COST_RATIO
    }
}

/// 元件连到的节点下标（未知量空间）。**不认识的类型返回 `None`**。
///
/// ⚠️ 加新元件类型时必须同步这里：漏了不会算错（整个网表退回稠密），
/// 但会**静默**丢掉稀疏 LU 的性能收益。`tests/sparse_lu.rs` 里有一张
/// "每种元件都要认"的清单守着。
pub fn element_nodes<const N: usize>(e: &Element) -> Option<Vec<usize>> {
    let mut out = Vec::with_capacity(4);
    match e {
        Element::Diode { a, k, .. } => {
            out.push(*a);
            out.push(*k);
        }
        Element::Resistor { a, b, .. }
        | Element::Capacitor { a, b, .. }
        | Element::Inductor { a, b, .. } => {
            out.push(*a);
            out.push(*b);
        }
        Element::Bjt { c, b, e, .. } => {
            out.push(*c);
            out.push(*b);
            out.push(*e);
        }
        Element::Jfet { d, g, s, .. } | Element::Mosfet { d, g, s, .. } => {
            out.push(*d);
            out.push(*g);
            out.push(*s);
        }
        // 三端非线性：屏/栅/阴（极间电容也在这三对之间）
        Element::Triode { p, g, k, .. } => {
            out.push(*p);
            out.push(*g);
            out.push(*k);
        }
        // 运放：p/m 是输入，out 是输出，branch 是输出电压源支路（**也是未知量**）
        Element::OpAmp {
            p,
            m,
            out: o,
            branch,
            ..
        } => {
            out.push(*p);
            out.push(*m);
            out.push(*o);
            out.push(*branch);
        }
        // 耦合电感：所有绕组的两个端子两两耦合（`stamp_port_admittance` 是稠密 M 矩阵）
        Element::CoupledInductors { ports, n, .. } => {
            for w in 0..(*n).min(ports.len()) {
                out.push(ports[w].0);
                out.push(ports[w].1);
            }
        }
        _ => return None,
    }
    let _ = N;
    Some(out)
}

/// 一个完整网表：元件 + 独立电压源 + 牛顿求解器。
#[derive(Debug, Clone)]
pub struct Netlist<const N: usize> {
    pub elems: Vec<Element>,
    /// `(支路号, 节点 a, 节点 b, 电压)`：`v(a) − v(b) = 电压`
    pub sources: Vec<(usize, usize, usize, f64)>,
    /// `(节点, 电压)`：**固定电位节点**（电源轨、输入源），不占未知量
    pub fixed: Vec<(usize, f64)>,
    /// 实时路径的提前退出阈值（两次迭代间的最大相对变化）。
    ///
    /// `0` = 关闭（严格跑满 `iters` 次）。默认 `1e-6`：实测在 4~5 次内满足，
    /// 与"跑满 8 次"的输出差异可忽略（DEVLOG E57）。
    pub fixed_tol: f64,
    /// 上一拍实际做了几次牛顿迭代（诊断用；子步进时是各子步之和）
    pub last_iters: usize,
    /// 上一拍实际拆了几步（诊断；正常音频恒为 1）
    pub last_substeps: usize,
    /// 上一拍是否正常收敛提交（`false` = 走了 DC 恢复兜底）
    pub last_accept: bool,
    /// 累计 DC 恢复次数（诊断；应长期为 0）
    pub last_recoveries: u64,
    /// 连续「DC 恢复」拍数（内部；到 [`MAX_FAIL_STREAK`] 强制 reset）
    fail_streak: usize,
    /// 上一拍收敛时的归一化残差（诊断用；没算就是 `NaN`）
    pub last_resid: f64,
    /// 残差收敛阈值（归一化）：`‖Y·v − b‖∞ / 行量级`
    ///
    /// 只靠 Δv 判收敛会**假收敛**（阻尼把人按住时 Δv 很小，但 KCL 还差很远）。
    /// 这个阈值是"最后一票"：Δv 过了还要看残差（E84）。
    pub resid_tol: f64,
    /// 实时路径的**硬上限**：没收敛时最多迭代到 `min(4×预算, 这个值)`。
    ///
    /// 默认 24。设成与预算相等就退回"严格跑满 `iters` 次"的老行为
    /// （压测单次迭代成本时用，见 `tests/sparklin_mna.rs::realtime_cpu_cost`）。
    pub rescue_cap: usize,
    /// 真正的未知量个数（= 节点未知量 + 电压源支路）。
    ///
    /// 生成器把固定电位节点排在**最大的几个下标**上，于是 LU 只需处理前 `unknowns` 行
    /// （`0` 表示"不裁剪"，等价于 `N`）。
    pub unknowns: usize,
    pub v: [f64; N],
    /// 上一拍的解（牛顿初值用线性外推 `2v − v_prev2`，实测能省掉一次迭代）
    v_prev2: [f64; N],
    has_prev2: bool,
    /// 牛顿迭代上限
    pub max_iter: usize,
    /// 收敛阈值（电压，V）
    pub tol: f64,
    /// 上一次 `solve_dc()` 的**归一化 KCL 残差**（诊断；NaN = 没算）
    ///
    /// DC 以前只判 Δv（`newton()`），不查残差 —— 于是"Δv 很小、KCL 并不成立"的
    /// **伪解**会被直接接受（下游 Freedist 报告 P1）。现在最后一级（gmin = 0）
    /// 必须残差达标，否则换起点重试，并把结果记在这里。
    pub last_dc_resid: f64,
    /// 上一次 `solve_dc()` 最终采用的 gmin（诊断；0.0 = 真实电路）
    pub last_dc_gmin: f64,
    /// 上一次 `solve_dc()` 在最后一级（gmin = 0）用了多少次牛顿迭代
    pub last_dc_iters: usize,
    /// 上一次 `solve_dc()` 是否换过起点重试（诊断；正常应为 false）
    pub last_dc_retried: bool,
    /// `true` 时 DC 残差不达标直接 `panic`（CI / 调试用；默认关闭，插件里不该崩）
    pub strict_dc: bool,
    /// 稀疏 LU 的符号分解（首次实时求解时构造；拓扑不变就一直用，见 E109）
    solve_plan: Option<SolvePlan>,
    /// 构造计划时 `elems` 的长度（元件被追加后要重建 —— 拓扑可能变了）
    plan_elems: usize,
    /// 是否已经尝试构造过计划（构造失败/不值得时不要每拍重试）
    plan_built: bool,
    /// `false` 时强制稠密（测试/诊断用；默认 `true`）
    sparse_enabled: bool,
    /// 诊断：走了多少次稀疏求解 / 回退稠密。`Cell` 没有原子开销，每拍最多几次 `+= 1`。
    sparse_calls: std::cell::Cell<u32>,
    dense_fallbacks: std::cell::Cell<u32>,
}

impl<const N: usize> Default for Netlist<N> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const N: usize> Netlist<N> {
    pub fn new() -> Self {
        Self {
            elems: Vec::new(),
            sources: Vec::new(),
            fixed: Vec::new(),
            fixed_tol: 1e-6,
            last_iters: 0,
            last_substeps: 1,
            last_accept: true,
            last_recoveries: 0,
            fail_streak: 0,
            last_resid: f64::NAN,
            resid_tol: 1e-6,
            rescue_cap: 24,
            unknowns: 0,
            v: [0.0; N],
            v_prev2: [0.0; N],
            has_prev2: false,
            max_iter: 200,
            tol: 1e-9,
            last_dc_resid: f64::NAN,
            last_dc_gmin: 0.0,
            last_dc_iters: 0,
            last_dc_retried: false,
            strict_dc: false,
            solve_plan: None,
            plan_elems: 0,
            plan_built: false,
            sparse_enabled: true,
            sparse_calls: std::cell::Cell::new(0),
            dense_fallbacks: std::cell::Cell::new(0),
        }
    }

    // ---- 链式 builder ----

    pub fn push(&mut self, e: Element) -> &mut Self {
        self.elems.push(e);
        self
    }
    pub fn resistor(&mut self, a: usize, b: usize, r: f64) -> &mut Self {
        self.push(Element::Resistor {
            a,
            b,
            r: floor_resistance(r),
        })
    }
    pub fn capacitor(&mut self, a: usize, b: usize, c: f64) -> &mut Self {
        self.push(Element::Capacitor {
            a,
            b,
            c,
            v_prev: 0.0,
        })
    }
    /// 电子三极管：屏 / 栅 / 阴三端（Koren 模型，见 `devices/triode.rs` 的型号常量）。
    ///
    /// ```no_run
    /// # use rustomp_dsp::{Netlist, T12AX7, GND};
    /// let mut net = Netlist::<6>::new();
    /// net.triode(T12AX7, 1, 2, GND);
    /// ```
    pub fn triode(
        &mut self,
        model: crate::devices::Triode,
        p: usize,
        g: usize,
        k: usize,
    ) -> &mut Self {
        self.push(Element::Triode {
            model,
            p,
            g,
            k,
            cap_v: [0.0; 3],
        })
    }

    /// 电感：`l` 是电感量（H），`rdc` 是绕线电阻（Ω，DC 时电感就等于它）。
    ///
    /// `rdc = 0` 会被 `floor_resistance` 夹到 1 mΩ；真实电路请写真实 DCR。
    pub fn inductor(&mut self, a: usize, b: usize, l: f64, rdc: f64) -> &mut Self {
        self.push(Element::Inductor {
            a,
            b,
            l,
            rdc,
            i_prev: 0.0,
        })
    }
    pub fn diode(&mut self, model: Diode, a: usize, k: usize) -> &mut Self {
        self.push(Element::Diode { model, a, k })
    }
    pub fn bjt(&mut self, model: Bjt, npn: bool, c: usize, b: usize, e: usize) -> &mut Self {
        self.push(Element::Bjt {
            model,
            consts: model.consts(),
            npn,
            c,
            b,
            e,
            q: [0.0; 2],
            lim: core::cell::Cell::new([0.0; 2]),
            inner: core::cell::Cell::new([0.0; 2]),
            q_stamp: core::cell::Cell::new([0.0; 2]),
        })
    }
    pub fn jfet(&mut self, model: Jfet, d: usize, g: usize, s: usize) -> &mut Self {
        self.push(Element::Jfet { model, d, g, s })
    }
    pub fn mosfet(&mut self, model: Nmos, d: usize, g: usize, s: usize) -> &mut Self {
        self.push(Element::Mosfet { model, d, g, s })
    }
    pub fn opamp(
        &mut self,
        model: OpAmpModel,
        p: usize,
        m: usize,
        out: usize,
        branch: usize,
    ) -> &mut Self {
        self.push(Element::opamp(model, p, m, out, branch))
    }
    /// 电压源（`v(a) − v(b) = value`），`branch` 必须唯一且 < N
    pub fn voltage_source(&mut self, branch: usize, a: usize, b: usize, value: f64) -> &mut Self {
        self.sources.push((branch, a, b, value));
        self
    }
    /// 把所有 BJT 的体电阻（`rb`/`re`/`rc`）清零，并刷新预计算常量。
    ///
    /// 返回被改动的管子数。**近似**（忽略 mV 级压降）换 CPU：
    /// 每只 BJT 每次装配的内层牛顿是实时路径的热点之一（详见
    /// [`crate::devices::bjt::Bjt::no_body_resistance`]）。
    ///
    /// ```no_run
    /// # use rustomp_dsp::{Netlist, BC549C, GND};
    /// let mut net = Netlist::<4>::new();
    /// net.bjt(BC549C, true, 1, 2, GND);
    /// net.strip_bjt_body_resistance();   // 4×BJT 电路上实测 RTF 1.42 → 0.88
    /// ```
    pub fn strip_bjt_body_resistance(&mut self) -> usize {
        let mut n = 0;
        for e in &mut self.elems {
            if let Element::Bjt { model, consts, .. } = e {
                if model.rb != 0.0 || model.re != 0.0 || model.rc != 0.0 {
                    *model = model.no_body_resistance();
                    *consts = model.consts();
                    n += 1;
                }
            }
        }
        n
    }

    /// **耦合电感 / 变压器**：`windings[k] = (节点a, 节点b, 绕线电阻)`，
    /// `l` 是**完整的电感矩阵**（对角自感，非对角互感 `M_ij = k_ij·√(L_i·L_j)`）。
    ///
    /// 绕组数 2..=[`MAX_WINDINGS`]；`l` 应当对称正定（`k < 1`）。DC 时每个绕组退化成
    /// 自己的 `rdc`。生成的代码由 `rustomp-import` 负责把 `L` + `K` 折算成这张矩阵。
    ///
    /// ```no_run
    /// # use rustomp_dsp::{Netlist, MAX_WINDINGS, GND};
    /// let l1 = 1.0f64;   // 1 H
    /// let l2 = 0.25f64;  // 匝比 2:1
    /// let k = 0.999f64;
    /// let mut l = [[0.0; MAX_WINDINGS]; MAX_WINDINGS];
    /// l[0][0] = l1;
    /// l[1][1] = l2;
    /// let m = k * (l1 * l2).sqrt();
    /// l[0][1] = m;
    /// l[1][0] = m;
    ///
    /// let mut net = Netlist::<5>::new();
    /// net.coupled_inductors(&[(1, GND, 0.0), (2, GND, 0.0)], &l);
    /// ```
    pub fn coupled_inductors(
        &mut self,
        windings: &[(usize, usize, f64)],
        l: &[[f64; MAX_WINDINGS]; MAX_WINDINGS],
    ) -> &mut Self {
        assert!(
            (2..=MAX_WINDINGS).contains(&windings.len()),
            "耦合电感需要 2..={MAX_WINDINGS} 个绕组（收到 {}）",
            windings.len()
        );
        let n = windings.len();
        let mut ports = [(GND, GND); MAX_WINDINGS];
        let mut rdc = [0.0; MAX_WINDINGS];
        for k in 0..n {
            ports[k] = (windings[k].0, windings[k].1);
            rdc[k] = floor_resistance(windings[k].2);
        }
        self.push(Element::CoupledInductors {
            ports,
            n,
            l: *l,
            rdc,
            i_prev: [0.0; MAX_WINDINGS],
            cache_dt: core::cell::Cell::new(f64::NAN),
            m: core::cell::Cell::new([[0.0; MAX_WINDINGS]; MAX_WINDINGS]),
            h: core::cell::Cell::new([[0.0; MAX_WINDINGS]; MAX_WINDINGS]),
        })
    }

    /// 声明真正的未知量个数（生成器会调用；固定节点排在它之后）。
    pub fn set_unknowns(&mut self, n: usize) {
        self.unknowns = n.min(N);
    }

    /// LU 实际要处理的行数。
    #[inline]
    fn solve_len(&self) -> usize {
        if self.unknowns == 0 {
            N
        } else {
            self.unknowns
        }
    }

    /// **实时求解入口**：有可用计划就走稀疏消元，主元退化/不值得时退回稠密（含部分主元）。
    ///
    /// 两条路径给出的是**同一个线性系统的解**，差别只在浮点累加顺序（实测与稠密
    /// 的相对差 ≤1e-9，见 `tests/sparse_lu.rs`）。
    fn solve_system(&self, sys: &Mna<N>) -> [f64; N] {
        #[cfg(debug_assertions)]
        let _ = self.sparse_enabled;
        if self.sparse_enabled {
            if let Some(plan) = &self.solve_plan {
                if let Some(v) = sys.solve_planned(plan, self.solve_len()) {
                    self.sparse_calls
                        .set(self.sparse_calls.get().wrapping_add(1));
                    return v;
                }
                // 有���划但主元退化：算一次"回退"（诊断里要能看见）
                self.dense_fallbacks
                    .set(self.dense_fallbacks.get().wrapping_add(1));
            }
        }
        sys.solve_len(self.solve_len())
    }

    /// 诊断：走了多少次稀疏求解（长期应当 ≈ 全部求解次数）。
    pub fn sparse_calls(&self) -> u32 {
        self.sparse_calls.get()
    }

    /// 诊断：回退稠密的次数（**应为 0**；非 0 说明主元退化或元件类型没被
    /// [`element_nodes`] 认识 —— 前者慢一次，后者整片退回稠密）。
    pub fn dense_fallbacks(&self) -> u32 {
        self.dense_fallbacks.get()
    }

    /// 诊断：符号分解的步数（`None` = 没走稀疏、走的是稠密）。
    pub fn solve_plan_steps(&self) -> Option<usize> {
        self.solve_plan.as_ref().map(|p| p.steps.len())
    }

    /// 测试/诊断用：关掉稀疏路径（`false`），强制走稠密。
    pub fn set_sparse_enabled(&mut self, on: bool) {
        self.sparse_enabled = on;
    }

    /// 按当前拓扑构造/重建符号分解（幂等；`worth_it` 不过就置 `None`）。
    fn refresh_plan_if_needed(&mut self) {
        if self.plan_built && self.plan_elems == self.elems.len() {
            return;
        }
        self.plan_built = true;
        self.plan_elems = self.elems.len();
        let n = self.solve_len();
        let fixed: Vec<usize> = self.fixed.iter().map(|(node, _)| *node).collect();
        self.solve_plan =
            SolvePlan::from_elems::<N>(&self.elems, n, &fixed).filter(|plan| plan.worth_it(n));
        self.sparse_calls.set(0);
        self.dense_fallbacks.set(0);
    }

    /// 固定一个节点的电位（电源轨、输入源），返回索引供 [`Self::set_fixed`] 用。
    pub fn fix_node(&mut self, node: usize, v: f64) -> usize {
        self.fixed.push((node, v));
        self.fixed.len() - 1
    }

    /// 设实时路径的迭代硬上限（默认 **24**）。
    pub fn set_rescue_cap(&mut self, cap: usize) -> &mut Self {
        self.rescue_cap = cap;
        self
    }

    /// 修改第 `idx` 个固定节点的电位（输入激励用；比电压源支路少两个未知量）
    pub fn set_fixed(&mut self, idx: usize, v: f64) {
        if let Some(entry) = self.fixed.get_mut(idx) {
            entry.1 = v;
        }
    }

    /// 修改第 `idx` 个电压源的电压（瞬态扫描用）
    pub fn set_voltage(&mut self, idx: usize, value: f64) {
        self.sources[idx].3 = value;
    }

    /// 电压源支路电流（收敛后有意义）
    pub fn source_current(&self, branch: usize) -> f64 {
        self.v[branch]
    }

    // ---- 求解 ----

    /// 装配**线性**部分（电阻/电容/独立源/运放）。实时路径每拍只做一次。
    fn stamp_linear(&self, sys: &mut Mna<N>, v: &[f64], dt: f64, dc: bool) {
        sys.clear();
        for &(node, volt) in &self.fixed {
            sys.fix_node(node, volt);
        }
        if sys.gmin() > 0.0 {
            let g = sys.gmin();
            for n in 1..N {
                sys.conductance(n, GND, g);
            }
        }
        for &(branch, a, b, value) in &self.sources {
            sys.voltage_source(branch, a, b, value);
        }
        for e in &self.elems {
            if !e.is_nonlinear() {
                e.stamp(sys, v, dt, dc);
            }
        }
    }

    /// 装配**非线性**部分（二极管/BJT/JFET/MOSFET）。
    fn stamp_nonlinear(&self, sys: &mut Mna<N>, v: &[f64], dt: f64, dc: bool) {
        for e in &self.elems {
            if e.is_nonlinear() {
                e.stamp(sys, v, dt, dc);
            }
        }
    }

    fn stamp_all(&self, sys: &mut Mna<N>, v: &[f64], dt: f64, dc: bool) {
        self.stamp_linear(sys, v, dt, dc);
        self.stamp_nonlinear(sys, v, dt, dc);
    }

    /// 牛顿迭代求解（直流工作点）。
    ///
    /// **gmin 步进**：先用 `gmin=1e-3` 把各节点"拽"到近似解，再逐级降到 **0**。
    /// 每一级都以上一级的解做热启动，最后一级是**真实电路**（没有 gmin）——
    /// 否则 gmin 会作为漏电导留在结果里（曾经把 0.2 V 分压成 0.1 V，就是踩了这个坑）。
    pub fn solve_dc(&mut self) -> [f64; N] {
        // 运放饱和处理：解出工作点后若有输出越界，钉在限幅上重解（分段线性迭代）
        for _ in 0..8 {
            let v = self.solve_dc_once();
            let mut changed = false;
            for e in &mut self.elems {
                if let Element::OpAmp {
                    model, out, pin, ..
                } = e
                {
                    if pin.is_none() {
                        let vout = if *out == GND { 0.0 } else { v[*out] };
                        let clamped = model.p.clamp_out(vout);
                        if (clamped - vout).abs() > 1e-9 {
                            *pin = Some(clamped);
                            changed = true;
                        }
                    }
                }
            }
            if !changed {
                self.v = v;
                for e in &mut self.elems {
                    e.commit(&self.v, 1.0, true);
                }
                return self.v;
            }
        }
        let v = self.solve_dc_once();
        self.v = v;
        for e in &mut self.elems {
            e.commit(&self.v, 1.0, true);
        }
        self.v
    }

    /// 把固定电位节点（电源轨 / 输入）的已知值写回解向量。
    fn fill_fixed(&self, v: &mut [f64; N]) {
        for &(node, volt) in &self.fixed {
            if node != GND && node < N {
                v[node] = volt;
            }
        }
    }

    /// DC 求解的残差复检：把候选解代回**真实电路**（gmin = 0）看 KCL 误差。
    ///
    /// 与瞬态路径的 `check_residual` 同一套判据（归一化 ∞ 范数），只是这里多装一次
    /// 线性部分 —— DC 只在初始化/reset 时跑，多一次装配无所谓。
    fn dc_residual(&self, v: &[f64; N]) -> f64 {
        let mut probe = Mna::<N>::new();
        probe.set_gmin(0.0);
        self.stamp_all(&mut probe, v, 1.0, true);
        probe.residual_norm(v, self.solve_len())
    }

    fn solve_dc_once(&mut self) -> [f64; N] {
        let levels = [
            1e-3, 1e-4, 1e-5, 1e-6, 1e-7, 1e-8, 1e-9, 1e-10, 1e-11, 1e-12, 0.0,
        ];
        let mut sys = Mna::<N>::new();
        let mut v = self.v;
        let mut iters_at_zero = 0;
        for &gmin in &levels {
            sys.set_gmin(gmin);
            match self.newton(&mut sys, v, 1.0, true) {
                Some((v_new, iters)) => {
                    v = v_new;
                    if gmin == 0.0 {
                        iters_at_zero = iters;
                    }
                }
                // 这一级没收敛：保留上一级的解继续往下（下一级 gmin 更小，通常更容易）
                None => {}
            }
        }

        // ---- 残差复检（P1）----
        // 只看 Δv 会**假收敛**：解被按住时 Δv 很小，KCL 却还差很远（P0 触发的伪解
        // 就是这么被接受的）。残差是最后一票。
        let mut resid = self.dc_residual(&v);
        self.last_dc_retried = false;
        if self.resid_tol > 0.0 && !(resid.is_finite() && resid <= self.resid_tol) {
            // 换起点重试：零向量 + 上一级（gmin = 1e-12）的解。
            // 伪解通常是"从热启动点被吸过去"的，换起点能跳出来。
            self.last_dc_retried = true;
            sys.set_gmin(0.0);
            let mut starts: Vec<[f64; N]> = Vec::with_capacity(3);
            let mut zero = [0.0; N];
            self.fill_fixed(&mut zero);
            starts.push(zero);
            starts.push(v);
            for start in starts {
                if let Some((cand, iters)) = self.newton(&mut sys, start, 1.0, true) {
                    let r = self.dc_residual(&cand);
                    if r.is_finite() && r < resid {
                        resid = r;
                        v = cand;
                        iters_at_zero = iters;
                    }
                    if resid <= self.resid_tol {
                        break;
                    }
                }
            }
        }
        self.last_dc_resid = resid;
        self.last_dc_gmin = 0.0;
        self.last_dc_iters = iters_at_zero;

        if std::env::var("RUSTOMP_DC_DEBUG").is_ok() {
            eprintln!(
                "[dc] resid={resid:.3e} iters={iters_at_zero} retried={}",
                self.last_dc_retried
            );
        }
        // 严格模式：CI / 调试里让伪解直接现形（插件里不要开，宿主会崩）
        if self.strict_dc && self.resid_tol > 0.0 {
            assert!(
                resid.is_finite() && resid <= self.resid_tol,
                "DC 残差 {resid:.3e} 未达标（可能落在伪解上；set strict_dc(true) 由调用方开启）"
            );
        }
        v
    }

    /// 内层牛顿迭代：给定线性化点 `v0`，迭代到收敛或超限。
    fn newton(
        &self,
        sys: &mut Mna<N>,
        mut v: [f64; N],
        dt: f64,
        dc: bool,
    ) -> Option<([f64; N], usize)> {
        // 固定电位节点（电源轨 / 输入）不在 LU 的行里：`solve_len` 给它们的槽位永远是 0。
        // **必须把已知电位补回解向量**：电容的 `v_prev`、非线性器件的线性化点
        // 都直接读 `v[]`；不补的话它们会把 8.2 V 的电源轨当成 0 V，
        // 瞬态第一拍就开始发散（实测 6e19 V）。
        let mut is_fixed = [false; N];
        for &(node, _) in &self.fixed {
            if node != GND && node < N {
                is_fixed[node] = true;
            }
        }
        self.fill_fixed(&mut v);
        for iter in 0..self.max_iter {
            self.stamp_all(sys, &v, dt, dc);
            let mut v_new = self.solve_system(&sys);
            self.fill_fixed(&mut v_new);
            let mut max_dv: f64 = 0.0;
            for i in 0..N {
                // 固定节点的“变化”不是误差（它是外部给定的），不参与收敛/阻尼判断
                if is_fixed[i] {
                    continue;
                }
                let d = (v_new[i] - v[i]).abs();
                max_dv = max_dv.max(d / (1.0 + v_new[i].abs()));
            }
            // 阻尼：大跳变时减半，防止结器件来回振荡
            if max_dv > 0.5 {
                for i in 0..N {
                    v[i] = 0.5 * (v[i] + v_new[i]);
                }
                self.fill_fixed(&mut v);
            } else {
                v = v_new;
            }
            if max_dv < self.tol {
                return Some((v, iter + 1));
            }
        }
        None
    }

    /// 瞬态推进一步（后向欧拉），返回新的节点电压。
    pub fn step(&mut self, dt: f64) -> [f64; N] {
        // 清掉直流求解留下的"钉住"状态（那是工作点才有的东西）
        for e in &mut self.elems {
            if let Element::OpAmp { pin, .. } = e {
                *pin = None;
            }
        }
        let mut sys = Mna::<N>::new();
        sys.set_gmin(1e-12);
        let v = self
            .newton(&mut sys, self.v, dt, false)
            .map(|(v, _)| v)
            .unwrap_or_else(|| {
                // 未收敛：退回一次更小步长的尝试（极端情况下保底）
                self.newton(&mut sys, self.v, dt * 0.1, false)
                    .map(|(v, _)| v)
                    .unwrap_or(self.v)
            });
        self.v = v;
        for e in &mut self.elems {
            e.commit(&self.v, dt, false);
        }
        self.v
    }

    /// **实时路径**：固定迭代次数（不判收敛），从上一拍解热启动。
    ///
    /// 为什么不用 `step()`：实时不允许"这一拍多迭代几次"，耗时必须是可预测的常数。
    ///
    /// ⚠️ **迭代次数是正确性参数，不是性能参数**（DEVLOG E50）：
    /// 次数不够时解会进入**次谐波极限环** —— 正弦输入下看不出任何异常（THD、谐波都对得上），
    /// 一旦换成方波/快速边沿，基频以下会冒出 −0 dB 量级的次谐波（听感是低频"噗噗"+ 高频发毛）。
    /// 验收时务必用**方波**测一次（见 `tests/sparklin_generated.rs::no_subharmonics_under_square_input`）。
    pub fn step_fixed(&mut self, dt: f64, iters: usize) -> [f64; N] {
        let delta = self.max_fixed_delta();
        // 快速路径：输入/电源轨的变化在正常范围内 → 与旧行为逐位一致
        let k_hint = if delta.is_finite() && delta > SUBSTEP_DELTA {
            ((delta / SUBSTEP_DELTA).ceil() as usize).clamp(2, MAX_SUBSTEPS)
        } else {
            1
        };
        if k_hint == 1 {
            self.last_substeps = 1;
            self.step_fixed_once(dt, iters);
            if self.last_accept {
                self.fail_streak = 0;
                return self.v;
            }
            // 没预料到的失败：从「未提交」的当前状态走子步救援
        }

        let target = self.fixed.clone();
        let mut k = k_hint.max(2);
        loop {
            if let Some((mut trial, iters_total, resid_max)) =
                self.try_substeps(dt, k, iters, &target)
            {
                trial.last_substeps = k;
                trial.last_iters = iters_total;
                trial.last_resid = resid_max;
                trial.last_accept = true;
                trial.fail_streak = 0;
                *self = trial;
                return self.v;
            }
            if k >= MAX_SUBSTEPS {
                break;
            }
            k = (k * 2).min(MAX_SUBSTEPS);
        }

        // 最后兜底：按目标固定电压解一次 DC。会有一次跳变，但绝不会永久冻结。
        self.fixed.clone_from(&target);
        self.solve_dc();
        self.v_prev2 = self.v;
        self.has_prev2 = false;
        self.last_substeps = k;
        self.last_accept = false;
        self.last_iters = 0;
        self.last_resid = f64::NAN;
        self.last_recoveries += 1;
        self.fail_streak += 1;
        if self.fail_streak >= MAX_FAIL_STREAK {
            self.reset();
            self.solve_dc();
        }
        self.v
    }

    /// 固定节点相对**上一拍提交解**的最大变化（V）。
    fn max_fixed_delta(&self) -> f64 {
        let mut d = 0.0f64;
        for &(node, volt) in &self.fixed {
            if node != GND && node < N {
                d = d.max((volt - self.v[node]).abs());
            }
        }
        d
    }

    /// 从一个**未被提交破坏**的状态出发，把一拍拆成 `k` 步；全部收敛才返回新状态。
    ///
    /// 返回 `(新状态, 总迭代数, 最大残差)`。任何一步失败 → `None`，调用方拿原状态
    /// 重试或走 DC 恢复。
    fn try_substeps(
        &self,
        dt: f64,
        k: usize,
        iters: usize,
        target: &[(usize, f64)],
    ) -> Option<(Self, usize, f64)> {
        let mut trial = self.clone();
        let v0: Vec<f64> = target.iter().map(|&(node, _)| trial.v[node]).collect();
        let sub_dt = dt / k as f64;
        let mut iters_total = 0usize;
        let mut resid_max = f64::NAN;
        for j in 1..=k {
            for (idx, &(_, vt)) in target.iter().enumerate() {
                let v = v0[idx] + (vt - v0[idx]) * (j as f64 / k as f64);
                if let Some(entry) = trial.fixed.get_mut(idx) {
                    entry.1 = v;
                }
            }
            trial.step_fixed_once(sub_dt, iters);
            iters_total += trial.last_iters;
            if trial.last_resid.is_finite() {
                resid_max = if resid_max.is_finite() {
                    resid_max.max(trial.last_resid)
                } else {
                    trial.last_resid
                };
            }
            if !trial.last_accept {
                return None;
            }
        }
        trial.fixed.clear();
        trial.fixed.extend_from_slice(target);
        Some((trial, iters_total, resid_max))
    }

    fn step_fixed_once(&mut self, dt: f64, iters: usize) -> [f64; N] {
        // 首次（或元件变了）时构造符号预分解：电路拓扑固定 ⇒ 只算一次（E109）。
        // 闸门：未知量 ≥ 8 且 fill-in 足够稀才走稀疏，否则 `solve_plan = None` → 稠密。
        self.refresh_plan_if_needed();
        // 线性部分（含运放状态、电容伴随导纳）每拍重建一次；
        // 牛顿迭代里只重装 3 只二极管 —— 这是实时档的主要优化。
        let mut base = Mna::<N>::new();
        // stamp_linear 内部会 clear()，这里不需要额外清零
        self.stamp_linear(&mut base, &self.v, dt, false);

        let tol = self.fixed_tol;
        // 初值：线性外推（热启动）。温启动让 2 次迭代就够用。
        let mut v = if self.has_prev2 {
            let mut guess = [0.0; N];
            let mut jump: f64 = 0.0;
            for i in 0..N {
                guess[i] = 2.0 * self.v[i] - self.v_prev2[i];
                jump = jump.max((guess[i] - self.v[i]).abs() / (1.0 + self.v[i].abs()));
            }
            // **外推只在信号平稳时有用**：遇到陡沿（例如管子从截止冲进饱和）外推会给出
            // 一个远离解的点，固定次数的牛顿从那里出发会直接发散。
            // 实测：设计器工程 pretty-face 在第 77 个样本炸到 1e25 V（迭代加到 40 也没用），
            // 跳变超过 10% 就退回上一拍解即可。稳态下外推仍然生效，性能不变。
            if jump > 0.1 {
                self.v
            } else {
                guess
            }
        } else {
            self.v
        };
        // 固定节点不外推（它们的值由外部给定）
        for &(node, volt) in &self.fixed {
            if node != GND && node < N {
                v[node] = volt;
            }
        }
        // **迭代预算 / 救援上限**：`iters` 是常规预算（稳态 2~3 次就收敛），
        // 但它在"还没收敛"时不该是硬天花板 —— 锗管（`Is≈5µA`）的结在 0.12 V 就有
        // ~0.7 S 的斜率，陡沿处 3 次迭代收敛不了。硬停在预算上会**把一个离谱的解
        // 留给下一拍**（实测 n2 冲到 16 V、输出摆到 −0.68 V，而收敛解是 [−0.16, +0.10]），
        // 之后越修越乱。所以留一条救援通道：最多 4 倍预算（且不超 24），
        // 只有确实没收敛时才走到那里；稳态成本不变。
        // 迭代预算：`iters` 是**常规预算**，`rescue_cap` 是**硬上限**。
        // - 开着残差兜底（`resid_tol > 0`，默认）：允许迭代到硬上限 —— 容易的拍
        //   2~3 次就因 Δv/残差达标退出，难的拍（实测 fuzz 第 91 拍要 17 次）才走到上限；
        // - 关掉残差（`resid_tol = 0`，CPU 基准用）：退回"严格跑满 `iters` 次"。
        let budget = iters.max(1);
        let cap = if self.resid_tol > 0.0 {
            self.rescue_cap.max(budget)
        } else {
            budget
        };
        self.last_iters = 0;
        let mut resid = f64::NAN;
        // 复检残差：把候选解代回**非线性**方程，看 KCL 误差（只多装一次非线性部分）
        let check_residual = |net: &Self, v: &[f64; N], base: &Mna<N>| -> f64 {
            let mut probe = base.clone();
            net.stamp_nonlinear(&mut probe, v, dt, false);
            probe.residual_norm(v, net.solve_len())
        };
        // 注：试过"干净牛顿步免残差复检"（未限幅 + 未阻尼就跳过复检，能省 ~20%），
        // 但本类电路在硬削波下 `pnjlim` 几乎每拍都触发，收益实测为 0 —— 没有采用。
        for _ in 0..cap {
            self.last_iters += 1;
            let mut sys = base.clone();
            self.stamp_nonlinear(&mut sys, &v, dt, false);
            let mut v_new = self.solve_system(&sys);
            // 固定节点不在 LU 行里，解里是 0 —— 补回已知值（电容历史 / 下一拍线性化要用）
            self.fill_fixed(&mut v_new);
            // Δv（两次迭代之间的最大相对变化）
            let mut max_dv: f64 = 0.0;
            for i in 0..N {
                max_dv = max_dv.max((v_new[i] - v[i]).abs() / (1.0 + v_new[i].abs()));
            }
            // **阻尼**：大跳变时减半（与 `newton()` 同一条规则）。
            // 指数型器件（BJT 结）在硬驱动下会来回振荡：不解阻尼时，同样的电路
            // 迭代次数加到 40 也不收敛，走带阻尼的 `step()` 则正常。
            if max_dv > 0.5 {
                for i in 0..N {
                    v[i] = 0.5 * (v[i] + v_new[i]);
                }
                self.fill_fixed(&mut v);
                continue;
            }
            v = v_new;
            // **收敛判据：Δv + 残差两票**（E84）。
            // 只看 Δv 会**假收敛**：解被按住时 Δv 很小，KCL 却还差很远。
            // 残差没过就继续迭代（用救援通道把预算放宽），而不是直接接受。
            if tol > 0.0 && max_dv < tol {
                if self.resid_tol <= 0.0 {
                    break; // 关掉复检（CPU 基准用）
                }
                resid = check_residual(self, &v, &base);
                if resid <= self.resid_tol {
                    break;
                }
            }
        }
        // 预算耗尽（或 Δv 一直不小）时也补一次复检：`last_resid` 要能反映真实收敛度
        if !resid.is_finite() {
            resid = check_residual(self, &v, &base);
        }
        self.last_resid = resid;
        // **兜底：不收敛就"丢掉这一拍"**（E90）。
        // 之前这里无条件把最后一轮迭代的解提交进状态 —— 一旦某一拍落进发散区
        // （实测 `pretty-face` 的 p1≈0.2…0.28 低电平处，残差停在 0.4），
        // 坏状态会**自我维持**：之后每一拍都从坏点热启动，12 次迭代全跑满也回不来，
        // 输出变成 ~2 kHz 的孤立尖峰串（−10 dBFS 量级），听感就是持续的"噼啪"爆音。
        // 现在：残差还离谱就保留上一拍的状态（电容/结电荷/运放都不动），下一拍重来。
        // 代价是这一拍输出"保持"上一拍的电压（比爆音好得多），而且只在极端点发生。
        let accept = self.resid_tol <= 0.0 || (resid.is_finite() && resid <= self.resid_tol * 1e3);
        self.last_accept = accept;
        if accept {
            self.v_prev2 = self.v;
            self.has_prev2 = true;
            self.v = v;
            for e in &mut self.elems {
                e.commit(&self.v, dt, false);
            }
        } else {
            // 保持旧状态：把 `v_prev2` 也压平，下一拍不要从"外推"起步
            self.v_prev2 = self.v;
            self.has_prev2 = false;
        }
        self.v
    }

    /// 按索引改一个电阻的值（电位器/开关用；值没变就不动，保证 `set_params` 便宜）。
    pub fn set_resistance(&mut self, idx: usize, r: f64) -> bool {
        let r = floor_resistance(r);
        if let Some(Element::Resistor { r: cur, .. }) = self.elems.get_mut(idx) {
            if *cur != r {
                *cur = r;
                return true;
            }
        }
        false
    }

    /// 加一个电阻并返回它的索引（便于之后用 [`Self::set_resistance`] 调参）。
    pub fn push_resistor(&mut self, a: usize, b: usize, r: f64) -> usize {
        let idx = self.elems.len();
        self.elems.push(Element::Resistor {
            a,
            b,
            r: floor_resistance(r),
        });
        idx
    }

    /// 复位所有动态状态（电容电压、运放输出）。
    pub fn reset(&mut self) {
        self.v = [0.0; N];
        self.v_prev2 = [0.0; N];
        self.has_prev2 = false;
        self.last_iters = 0;
        self.last_substeps = 1;
        self.last_accept = true;
        self.last_resid = f64::NAN;
        self.fail_streak = 0;
        for e in &mut self.elems {
            if let Element::Capacitor { v_prev, .. } = e {
                *v_prev = 0.0;
            }
            if let Element::Inductor { i_prev, .. } = e {
                *i_prev = 0.0;
            }
            if let Element::Triode { cap_v, .. } = e {
                *cap_v = [0.0; 3];
            }
            if let Element::CoupledInductors { i_prev, .. } = e {
                *i_prev = [0.0; MAX_WINDINGS];
            }
            if let Element::Bjt {
                q,
                lim,
                inner,
                q_stamp,
                ..
            } = e
            {
                *q = [0.0; 2];
                lim.set([0.0; 2]);
                inner.set([0.0; 2]);
                q_stamp.set([0.0; 2]);
            }
            if let Element::OpAmp { state, pin, .. } = e {
                state.reset();
                *pin = None;
            }
        }
    }
}
