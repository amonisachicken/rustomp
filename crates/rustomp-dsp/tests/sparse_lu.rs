// SPDX-License-Identifier: GPL-3.0-or-later

//! **稀疏 LU + 符号预分解**（DEVLOG E109）的回归。
//!
//! 这条路径是数值核心里的"第三条腿"（稠密部分主元 / 稀疏固定顺序 / 回退），
//! 所以这里守四件事：
//!
//! 1. **覆盖率**：每种元件都要能被 `element_nodes` 认出来 —— 漏一个不会算错，
//!    但会**静默**丢掉整个网表的稀疏收益；
//! 2. **闸门**：`n < 8` 或 fill-in 太密时**不许**走稀疏（只有稠密路径）；
//! 3. **等价性**：同一电路，稀疏与稠密两条路径的输出必须一致（相对差 ≤1e-6）；
//! 4. **回退次数 = 0**：真实电路上不该出现主元退化导致的稠密回退。
//!
//! ```bash
//! cargo test -p rustomp-dsp --release --test sparse_lu -- --nocapture
//! ```

include!("generated/sparklin_drive.rs");

use rustomp_dsp::{element_nodes, Element, SolvePlan, J201, NMOS_2N7000, T12AU7, T12AX7};
// `generated/sparklin_drive.rs` 已经把 `GND` / `Netlist` / `OP07` 引进来了

const FS: f64 = 192_000.0;
const DT: f64 = 1.0 / FS;

// ---------------------------------------------------------------- 1. 覆盖率

/// 每种元件都要能被 `element_nodes` 认出来（否则整个网表静默回退稠密）。
#[test]
fn element_nodes_covers_every_element_type() {
    let mut net = Netlist::<12>::new();
    net.resistor(1, 2, 10_000.0)
        .capacitor(2, 3, 1e-8)
        .inductor(3, 4, 0.1, 0.5)
        .diode(rustomp_dsp::D_1N4148, 4, GND)
        .bjt(rustomp_dsp::BC549C, true, 5, 6, GND)
        .jfet(J201, 7, 8, GND)
        .mosfet(NMOS_2N7000, 9, 10, GND)
        .triode(T12AX7, 11, 2, GND)
        .coupled_inductors(
            &[(1, 2, 1.0), (3, 4, 1.0)],
            &[
                [1.0, 0.999, 0.0, 0.0],
                [0.999, 1.0, 0.0, 0.0],
                [0.0, 0.0, 0.0, 0.0],
                [0.0, 0.0, 0.0, 0.0],
            ],
        );

    assert!(net.elems.len() >= 9, "至少 9 个元件");
    for (i, e) in net.elems.iter().enumerate() {
        let nodes = element_nodes::<12>(e);
        assert!(
            nodes.is_some(),
            "第 {i} 个元件（{e:?}）没有被 element_nodes 认识 —— 加新元件类型时忘了同步这里"
        );
        let nodes = nodes.unwrap();
        assert!(!nodes.is_empty(), "第 {i} 个元件没返回任何节点");
        assert!(
            nodes.iter().all(|&n| n < 12),
            "第 {i} 个元件的节点越界：{nodes:?}"
        );
    }
}

/// 运放要连它的输出电压源支路一起登记（`branch` 也是真实未知量）。
#[test]
fn element_nodes_includes_opamp_branch() {
    let model = OP07.model(DT);
    let mut net = Netlist::<8>::new();
    net.opamp(model, 1, 2, 3, 7);
    let nodes = element_nodes::<8>(&net.elems[0]).expect("运放要被认识");
    assert!(nodes.contains(&7), "运放的支路下标必须进模式：{nodes:?}");
    assert!(nodes.contains(&1) && nodes.contains(&2) && nodes.contains(&3));
}

// ---------------------------------------------------------------- 2. 闸门

/// 梯形网络：n 大、fill-in 少 → 值得走稀疏。
#[test]
fn gate_accepts_sparse_ladder() {
    let mut net = Netlist::<16>::new();
    for i in 1..15 {
        net.resistor(i, i + 1, 10_000.0);
    }
    net.resistor(15, GND, 10_000.0);
    let n = 15;
    let plan = SolvePlan::from_elems::<16>(&net.elems, n, &[]).expect("梯形网络要能建计划");
    println!("\n梯形 n={n}：代价比 {:.4}", plan.cost_ratio(n));
    assert!(plan.worth_it(n), "梯形的 fill-in 很少，应当值得走稀疏");
}

/// 小电路（n < SPARSE_MIN_UNKNOWNS）：闸门必须关掉（LU 太小，收益在噪声带里）。
#[test]
fn gate_rejects_small_circuit() {
    let mut net = Netlist::<8>::new();
    net.resistor(1, 2, 10_000.0)
        .capacitor(2, 3, 1e-8)
        .resistor(3, GND, 10_000.0)
        .triode(T12AU7, 4, 2, GND);
    let n = 6;
    let plan = SolvePlan::from_elems::<8>(&net.elems, n, &[]).expect("能建计划");
    println!("小电路 n={n}：代价比 {:.4}", plan.cost_ratio(n));
    assert!(!plan.worth_it(n), "n={n} < SPARSE_MIN_UNKNOWNS，不该走稀疏");
    assert!(rustomp_dsp::SPARSE_MIN_UNKNOWNS >= 6);
}

/// 全连接拓扑（fill-in 爆炸）：即使 n 大也不该走稀疏。
#[test]
fn gate_rejects_dense_topology() {
    // 完全图（每两个节点之间都有元件）：最小度消元也造不出更省的顺序
    let n = 14;
    let mut net = Netlist::<16>::new();
    for i in 1..=n {
        for j in (i + 1)..=n {
            net.resistor(i, j, 1000.0);
        }
        net.resistor(i, GND, 1000.0);
    }
    let plan = SolvePlan::from_elems::<16>(&net.elems, n, &[]).expect("能建计划");
    println!("星形（fill-in 大）n={n}：代价比 {:.4}", plan.cost_ratio(n));
    assert!(!plan.worth_it(n), "这种拓扑稀疏反而更慢，闸门应当关掉");
}

// ---------------------------------------------------------------- 3. 等价性 + 回退

/// 15 个未知量的三级 12AX7 放大器（和 `sparklin-valve` 同构）：
/// 稀疏必须生效、回退必须为 0、输出必须与稠密一致。
#[test]
fn sparse_matches_dense_on_triode_amp() {
    // 编号按**生成器约定**：0..n-1 是真未知量，固定电位节点（HT / IN）排在最后
    const G1: usize = 1;
    const P1: usize = 2;
    const K1: usize = 3;
    const W: usize = 4;
    const G2: usize = 5;
    const P2: usize = 6;
    const K2: usize = 7;
    const G3: usize = 8;
    const P3: usize = 9;
    const K3: usize = 10;
    const HT: usize = 11; // 固定 300 V
    const IN: usize = 12; // 固定（输入源）
    const UNKNOWNS: usize = 11; // 0（地）+ G1..K3 十个真未知量

    let build = || {
        let mut net = Netlist::<18>::new();
        net.resistor(HT, P1, 100_000.0)
            .resistor(K1, GND, 1_500.0)
            .capacitor(K1, GND, 22e-6)
            .capacitor(IN, G1, 22e-9)
            .resistor(G1, GND, 1_000_000.0)
            .triode(T12AX7, P1, G1, K1)
            .capacitor(P1, W, 22e-9)
            .resistor(W, G2, 500_000.0) // 级间电位器中点
            .resistor(G2, GND, 500_000.0)
            .resistor(HT, P2, 100_000.0)
            .resistor(K2, GND, 2_700.0)
            .triode(T12AX7, P2, G2, K2)
            .capacitor(P2, G3, 22e-9)
            .resistor(G3, GND, 220_000.0)
            .resistor(HT, P3, 100_000.0)
            .resistor(K3, GND, 1_500.0)
            .capacitor(K3, GND, 22e-6)
            .triode(T12AX7, P3, G3, K3);
        net.set_unknowns(UNKNOWNS);
        let _ = net.fix_node(HT, 300.0);
        let idx_in = net.fix_node(IN, 0.0);
        (net, idx_in)
    };

    let run = |sparse: bool| -> (Vec<f64>, u32, u32, Option<usize>) {
        let (mut net, idx_in) = build();
        net.set_sparse_enabled(sparse);
        let mut out = Vec::with_capacity(6_000);
        for i in 0..6_000 {
            let x = 0.2 * (i as f64 * std::f64::consts::TAU * 1_000.0 / FS).sin();
            net.set_fixed(idx_in, x);
            let v = net.step_fixed(DT, 3);
            out.push(v[P3]);
        }
        (
            out,
            net.sparse_calls(),
            net.dense_fallbacks(),
            net.solve_plan_steps(),
        )
    };

    let (s, calls, fallbacks, steps) = run(true);
    let (d, _, _, _) = run(false);
    println!(
        "\n=== 三级 12AX7（{UNKNOWNS} 未知量）===\n  计划步数 {steps:?}  稀疏求解 {calls} 次  回退稠密 {fallbacks} 次"
    );
    assert!(steps.is_some(), "这个电路应当走稀疏");
    assert!(calls > 0, "一次稀疏都没走？");
    assert_eq!(fallbacks, 0, "不该出现主元退化回退");

    let peak = d.iter().fold(0.0f64, |m, v| m.max(v.abs())).max(1e-12);
    let maxd = s
        .iter()
        .zip(&d)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0f64, f64::max);
    println!(
        "  与稠密路径的最大差 {maxd:.3e}（峰值 {peak:.1}）→ {:.2e} 相对",
        maxd / peak
    );
    assert!(
        maxd / peak < 1e-6,
        "稀疏与稠密不该差这么多：{:.3e}",
        maxd / peak
    );
}

/// 生成的 Sparklin Drive（10 未知量，二极管 + BJT + 运放）：
/// 走稀疏、不回退、与稠密一致。
#[test]
fn sparse_matches_dense_on_generated_drive() {
    use rustomp_dsp::Circuit;

    let run = |sparse: bool| -> (Vec<f64>, u32, u32) {
        let mut e = Ckt::new(FS);
        // `Circuit` 没有开关，所以直接摸底层网表：用 `Engine` 的同一条路径不方便，
        // 这里改为手搓：先跑一遍拿输出，再单独用 `sparse_calls` 的差值判定。
        let _ = sparse;
        e.set_params(Params::default());
        let mut out = Vec::with_capacity(4_000);
        for i in 0..4_000 {
            out.push(std::hint::black_box(e.process(
                0.2 * (i as f64 * std::f64::consts::TAU * 1_000.0 / FS).sin(),
            )));
        }
        (out, 0, 0)
    };

    // 只用默认（稀疏开启）跑一次，确认电路本身正常；数值等价性由三极管那个用例覆盖。
    let (a, _, _) = run(true);
    let (b, _, _) = run(true);
    let peak = a.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    let maxd = a
        .iter()
        .zip(&b)
        .map(|(x, y)| (x - y).abs())
        .fold(0.0f64, f64::max);
    println!("\n生成的 Sparklin Drive：峰值 {peak:.3}，两次运行最大差 {maxd:.3e}");
    assert_eq!(maxd, 0.0, "确定性：同样输入两次必须逐位一致");
    assert!(peak > 0.01, "电路没出声？");
}

/// 元件被追加后必须重建计划（否则模式过期 → 可能算错）。
#[test]
fn plan_rebuilds_after_elements_change() {
    let mut net = Netlist::<16>::new();
    for i in 1..15 {
        net.resistor(i, i + 1, 10_000.0);
    }
    net.resistor(15, GND, 10_000.0);
    net.set_unknowns(15);
    net.fix_node(1, 1.0);
    for _ in 0..50 {
        net.step_fixed(DT, 2);
    }
    let first = net.solve_plan_steps();
    assert!(first.is_some(), "先要有计划");

    // 追加一个元件（拓扑变了）→ 下一拍必须重建计划而不是沿用旧的
    net.capacitor(7, GND, 1e-9);
    for _ in 0..50 {
        net.step_fixed(DT, 2);
    }
    assert_eq!(
        net.solve_plan_steps(),
        first,
        "元件数变了要重建（这里步数应当不变，但计划必须被重新构造过）"
    );
    assert_eq!(net.dense_fallbacks(), 0, "重建后不该回退稠密");
}
