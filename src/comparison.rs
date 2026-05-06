//! Step 6 — Reference branch comparison.
//!
//! At end-of-run, fetches a snapshot of the SonarQube state for both the
//! reference branch (typically `main`, configured via `sonar.reference_branch`
//! or `--reference-branch`) and the current working branch, diffs them, and
//! surfaces regressions to the user. The comparison is purely informational
//! for the orchestrator's purposes — it never modifies code — but a regression
//! escalates the process exit code to `2` so CI catches it.

use anyhow::Result;
use std::collections::BTreeMap;
use tracing::{info, warn};

use crate::sonar::SonarClient;

/// Headline metrics fetched for both branches. Order matters: the markdown
/// table renders them in this order.
pub const COMPARISON_METRICS: &[&str] = &[
    "bugs",
    "vulnerabilities",
    "code_smells",
    "security_hotspots",
    "coverage",
    "duplicated_lines_density",
];

/// Severity buckets we surface (others are folded into "OTHER" if Sonar
/// invents new ones).
pub const SEVERITIES: &[&str] = &["BLOCKER", "CRITICAL", "MAJOR", "MINOR", "INFO"];

#[derive(Debug, Clone)]
pub struct QgCondition {
    pub metric: String,
    pub status: String,
    pub actual: Option<String>,
    pub error_threshold: Option<String>,
    pub comparator: Option<String>,
}

#[derive(Debug, Clone)]
pub struct QualityGate {
    pub status: String,
    pub conditions: Vec<QgCondition>,
}

#[derive(Debug, Clone)]
pub struct BranchSnapshot {
    pub branch: String,
    pub quality_gate: Option<QualityGate>,
    pub measures: BTreeMap<String, f64>,
    pub severity_counts: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RegressionKind {
    QualityGate,
    Measure,
    Severity,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct Regression {
    pub kind: RegressionKind,
    /// Short label shown in the markdown table / stdout summary.
    pub label: String,
    pub reference_value: String,
    pub current_value: String,
    pub note: String,
}

#[derive(Debug, Clone)]
pub struct BranchComparison {
    pub reference: BranchSnapshot,
    pub current: BranchSnapshot,
    pub regressions: Vec<Regression>,
}

impl BranchComparison {
    pub fn has_regressions(&self) -> bool {
        !self.regressions.is_empty()
    }
}

/// Fetch a `BranchSnapshot` from SonarQube. Best-effort: missing pieces
/// (e.g. server returns 404 for the QG of a never-analyzed branch) are
/// silently absent rather than fatal.
pub async fn snapshot(client: &SonarClient, branch: &str) -> Result<BranchSnapshot> {
    let quality_gate = client.get_quality_gate(Some(branch)).await?;
    let measures = client
        .get_branch_measures(Some(branch), COMPARISON_METRICS)
        .await
        .unwrap_or_default();
    let severity_counts = client
        .get_severity_counts(Some(branch))
        .await
        .unwrap_or_default();
    Ok(BranchSnapshot {
        branch: branch.to_string(),
        quality_gate,
        measures,
        severity_counts,
    })
}

/// Run the full Step 6 comparison: snapshots both branches and computes
/// regressions. Returns `Ok(None)` when the comparison cannot be produced
/// (e.g. Community Edition, missing reference branch in Sonar) — caller
/// is expected to log and continue.
pub async fn run_comparison(
    client: &SonarClient,
    reference_branch: &str,
    current_branch: &str,
) -> Result<Option<BranchComparison>> {
    if !client.supports_branches() {
        warn!(
            "SonarQube Community Edition cannot compare branches — skipping reference branch comparison"
        );
        return Ok(None);
    }
    if reference_branch == current_branch {
        warn!(
            "Reference branch ({}) is the same as the current branch — skipping comparison",
            reference_branch
        );
        return Ok(None);
    }
    info!(
        "Comparing current branch '{}' against reference '{}'",
        current_branch, reference_branch
    );
    let reference = snapshot(client, reference_branch).await?;
    let current = snapshot(client, current_branch).await?;

    if reference.quality_gate.is_none()
        && reference.measures.is_empty()
        && reference.severity_counts.is_empty()
    {
        warn!(
            "Reference branch '{}' has no SonarQube data yet — skipping comparison",
            reference_branch
        );
        return Ok(None);
    }

    let regressions = detect_regressions(&reference, &current);
    Ok(Some(BranchComparison {
        reference,
        current,
        regressions,
    }))
}

/// Detect regressions: where current is worse than reference. "Worse" depends
/// on the metric direction:
/// - bugs/vulnerabilities/code_smells/security_hotspots/duplicated_lines_density: lower is better
/// - coverage: higher is better
fn detect_regressions(reference: &BranchSnapshot, current: &BranchSnapshot) -> Vec<Regression> {
    let mut out = Vec::new();

    // Quality Gate: ERROR on current while reference was OK is a regression.
    if let (Some(ref_qg), Some(cur_qg)) = (&reference.quality_gate, &current.quality_gate) {
        if cur_qg.status == "ERROR" && ref_qg.status != "ERROR" {
            out.push(Regression {
                kind: RegressionKind::QualityGate,
                label: "Quality Gate".to_string(),
                reference_value: ref_qg.status.clone(),
                current_value: cur_qg.status.clone(),
                note: cur_qg
                    .conditions
                    .iter()
                    .filter(|c| c.status == "ERROR")
                    .map(|c| c.metric.clone())
                    .collect::<Vec<_>>()
                    .join(", "),
            });
        }
    }

    // Measures
    for metric in COMPARISON_METRICS {
        let r = reference.measures.get(*metric);
        let c = current.measures.get(*metric);
        if let (Some(rv), Some(cv)) = (r, c) {
            if is_measure_regression(metric, *rv, *cv) {
                out.push(Regression {
                    kind: RegressionKind::Measure,
                    label: (*metric).to_string(),
                    reference_value: format_number(*rv),
                    current_value: format_number(*cv),
                    note: direction_note(metric).to_string(),
                });
            }
        }
    }

    // Severity counts: any new BLOCKER/CRITICAL is a regression. MAJOR+ growth
    // is reported but we only flag B/C as regressions to keep noise low.
    for sev in ["BLOCKER", "CRITICAL"] {
        let r = reference.severity_counts.get(sev).copied().unwrap_or(0);
        let c = current.severity_counts.get(sev).copied().unwrap_or(0);
        if c > r {
            out.push(Regression {
                kind: RegressionKind::Severity,
                label: format!("issues:{}", sev),
                reference_value: r.to_string(),
                current_value: c.to_string(),
                note: format!("+{} new {} issue(s)", c - r, sev),
            });
        }
    }

    out
}

fn is_measure_regression(metric: &str, reference: f64, current: f64) -> bool {
    let eps = 1e-6;
    match metric {
        "coverage" => current + eps < reference,
        // lower-is-better metrics
        "bugs"
        | "vulnerabilities"
        | "code_smells"
        | "security_hotspots"
        | "duplicated_lines_density" => current > reference + eps,
        _ => false,
    }
}

fn direction_note(metric: &str) -> &'static str {
    match metric {
        "coverage" => "lower than reference",
        _ => "higher than reference",
    }
}

fn format_number(v: f64) -> String {
    if (v - v.trunc()).abs() < 1e-9 {
        format!("{}", v as i64)
    } else {
        format!("{:.2}", v)
    }
}

/// Render the comparison as a markdown section suitable for appending to
/// `REPORT.md`.
pub fn render_markdown(cmp: &BranchComparison) -> String {
    let mut s = String::new();
    s.push_str("## Reference branch comparison\n\n");
    s.push_str(&format!(
        "Reference: `{}` · Current: `{}`\n\n",
        cmp.reference.branch, cmp.current.branch
    ));

    s.push_str("### Quality Gate\n\n");
    let r_qg = cmp
        .reference
        .quality_gate
        .as_ref()
        .map(|q| q.status.as_str())
        .unwrap_or("(unknown)");
    let c_qg = cmp
        .current
        .quality_gate
        .as_ref()
        .map(|q| q.status.as_str())
        .unwrap_or("(unknown)");
    s.push_str(&format!("| Branch | Status |\n|---|---|\n"));
    s.push_str(&format!("| {} | {} |\n", cmp.reference.branch, r_qg));
    s.push_str(&format!("| {} | {} |\n\n", cmp.current.branch, c_qg));
    if let Some(cur_qg) = &cmp.current.quality_gate {
        let failed: Vec<&QgCondition> =
            cur_qg.conditions.iter().filter(|c| c.status == "ERROR").collect();
        if !failed.is_empty() {
            s.push_str("**Failed QG conditions on current branch:**\n\n");
            for c in failed {
                s.push_str(&format!(
                    "- `{}` actual={} threshold={} ({})\n",
                    c.metric,
                    c.actual.clone().unwrap_or_else(|| "?".into()),
                    c.error_threshold.clone().unwrap_or_else(|| "?".into()),
                    c.comparator.clone().unwrap_or_else(|| "?".into()),
                ));
            }
            s.push('\n');
        }
    }

    s.push_str("### Measures\n\n");
    s.push_str("| Metric | Reference | Current | Δ |\n|---|---:|---:|---:|\n");
    for metric in COMPARISON_METRICS {
        let r = cmp.reference.measures.get(*metric);
        let c = cmp.current.measures.get(*metric);
        let r_str = r.map(|v| format_number(*v)).unwrap_or_else(|| "—".into());
        let c_str = c.map(|v| format_number(*v)).unwrap_or_else(|| "—".into());
        let delta = match (r, c) {
            (Some(rv), Some(cv)) => format_signed(*cv - *rv),
            _ => "—".into(),
        };
        s.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            metric, r_str, c_str, delta
        ));
    }
    s.push('\n');

    s.push_str("### Issues by severity\n\n");
    s.push_str("| Severity | Reference | Current | Δ |\n|---|---:|---:|---:|\n");
    for sev in SEVERITIES {
        let r = cmp.reference.severity_counts.get(*sev).copied().unwrap_or(0);
        let c = cmp.current.severity_counts.get(*sev).copied().unwrap_or(0);
        let delta = (c as i64) - (r as i64);
        s.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            sev,
            r,
            c,
            format_signed_int(delta)
        ));
    }
    s.push('\n');

    if cmp.regressions.is_empty() {
        s.push_str("**No regressions detected against reference branch.**\n");
    } else {
        s.push_str(&format!(
            "**{} regression(s) detected against reference branch:**\n\n",
            cmp.regressions.len()
        ));
        for r in &cmp.regressions {
            s.push_str(&format!(
                "- `{}` — reference={} current={} ({})\n",
                r.label, r.reference_value, r.current_value, r.note
            ));
        }
    }
    s
}

/// Render a compact one-block stdout summary suitable for `info!` logging.
pub fn render_summary(cmp: &BranchComparison) -> String {
    let mut s = String::new();
    s.push_str(&format!(
        "Reference branch comparison: '{}' vs '{}'\n",
        cmp.reference.branch, cmp.current.branch
    ));
    if cmp.regressions.is_empty() {
        s.push_str("  ✓ No regressions detected.");
    } else {
        s.push_str(&format!("  ⚠ {} regression(s):\n", cmp.regressions.len()));
        for r in &cmp.regressions {
            s.push_str(&format!(
                "    - {}: {} → {} ({})\n",
                r.label, r.reference_value, r.current_value, r.note
            ));
        }
    }
    s
}

fn format_signed(v: f64) -> String {
    if v.abs() < 1e-9 {
        "0".to_string()
    } else if v > 0.0 {
        format!("+{}", format_number(v))
    } else {
        format!("-{}", format_number(-v))
    }
}

fn format_signed_int(v: i64) -> String {
    if v == 0 {
        "0".to_string()
    } else if v > 0 {
        format!("+{}", v)
    } else {
        format!("{}", v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(branch: &str, qg: Option<&str>, m: &[(&str, f64)], s: &[(&str, u64)]) -> BranchSnapshot {
        BranchSnapshot {
            branch: branch.to_string(),
            quality_gate: qg.map(|status| QualityGate {
                status: status.to_string(),
                conditions: Vec::new(),
            }),
            measures: m.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
            severity_counts: s.iter().map(|(k, v)| (k.to_string(), *v)).collect(),
        }
    }

    #[test]
    fn no_regressions_when_current_is_better() {
        let r = snap(
            "main",
            Some("OK"),
            &[("bugs", 10.0), ("coverage", 70.0), ("code_smells", 30.0)],
            &[("BLOCKER", 1), ("CRITICAL", 2)],
        );
        let c = snap(
            "feat",
            Some("OK"),
            &[("bugs", 5.0), ("coverage", 80.0), ("code_smells", 25.0)],
            &[("BLOCKER", 0), ("CRITICAL", 1)],
        );
        assert!(detect_regressions(&r, &c).is_empty());
    }

    #[test]
    fn regression_when_bugs_increase() {
        let r = snap("main", Some("OK"), &[("bugs", 5.0)], &[]);
        let c = snap("feat", Some("OK"), &[("bugs", 9.0)], &[]);
        let regs = detect_regressions(&r, &c);
        assert_eq!(regs.len(), 1);
        assert_eq!(regs[0].kind, RegressionKind::Measure);
        assert_eq!(regs[0].label, "bugs");
    }

    #[test]
    fn regression_when_coverage_drops() {
        let r = snap("main", Some("OK"), &[("coverage", 80.0)], &[]);
        let c = snap("feat", Some("OK"), &[("coverage", 75.0)], &[]);
        let regs = detect_regressions(&r, &c);
        assert_eq!(regs.len(), 1);
        assert_eq!(regs[0].label, "coverage");
    }

    #[test]
    fn regression_when_qg_flips_to_error() {
        let r = snap("main", Some("OK"), &[], &[]);
        let c = snap("feat", Some("ERROR"), &[], &[]);
        let regs = detect_regressions(&r, &c);
        assert!(regs.iter().any(|r| r.kind == RegressionKind::QualityGate));
    }

    #[test]
    fn no_qg_regression_when_already_error_on_reference() {
        let r = snap("main", Some("ERROR"), &[], &[]);
        let c = snap("feat", Some("ERROR"), &[], &[]);
        assert!(detect_regressions(&r, &c).is_empty());
    }

    #[test]
    fn regression_when_blocker_count_grows() {
        let r = snap("main", Some("OK"), &[], &[("BLOCKER", 0)]);
        let c = snap("feat", Some("OK"), &[], &[("BLOCKER", 2)]);
        let regs = detect_regressions(&r, &c);
        assert!(regs.iter().any(|r| r.label == "issues:BLOCKER"));
    }

    #[test]
    fn render_markdown_contains_table_headers() {
        let r = snap("main", Some("OK"), &[("bugs", 5.0)], &[("BLOCKER", 0)]);
        let c = snap("feat", Some("OK"), &[("bugs", 7.0)], &[("BLOCKER", 1)]);
        let cmp = BranchComparison {
            reference: r.clone(),
            current: c.clone(),
            regressions: detect_regressions(&r, &c),
        };
        let md = render_markdown(&cmp);
        assert!(md.contains("## Reference branch comparison"));
        assert!(md.contains("### Quality Gate"));
        assert!(md.contains("### Measures"));
        assert!(md.contains("### Issues by severity"));
        assert!(md.contains("regression"));
    }

    #[test]
    fn render_markdown_no_regressions_message() {
        let r = snap("main", Some("OK"), &[("bugs", 5.0)], &[]);
        let c = snap("feat", Some("OK"), &[("bugs", 5.0)], &[]);
        let cmp = BranchComparison {
            reference: r.clone(),
            current: c.clone(),
            regressions: detect_regressions(&r, &c),
        };
        let md = render_markdown(&cmp);
        assert!(md.contains("No regressions detected"));
    }

    #[test]
    fn format_signed_helpers() {
        assert_eq!(format_signed(0.0), "0");
        assert_eq!(format_signed(2.5), "+2.50");
        assert_eq!(format_signed(-1.0), "-1");
        assert_eq!(format_signed_int(0), "0");
        assert_eq!(format_signed_int(3), "+3");
        assert_eq!(format_signed_int(-2), "-2");
    }
}
