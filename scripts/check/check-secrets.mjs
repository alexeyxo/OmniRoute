#!/usr/bin/env node
// Scan for secrets with gitleaks. Use --staged for a blocking index scan.
// Directory scans are advisory unless --ratchet finds a measured regression.
// Use --json for structured output and --quiet to suppress diagnostics.
// CHECK_SECRETS_DIR_TIMEOUT_MS limits each directory scan. Two timeouts exit 2.

import fs from "node:fs";
import { execFileSync, spawnSync } from "node:child_process";
import path from "node:path";

import { isMainModule } from "../lib/is-main-module.mjs";

const ROOT = process.cwd();
const QUIET = process.argv.includes("--quiet");
const PRINT_JSON = process.argv.includes("--json");
const RATCHET = process.argv.includes("--ratchet");
const STAGED = process.argv.includes("--staged");
const GITLEAKS_CONFIG = path.join(ROOT, ".gitleaks.toml");
const BASELINE_PATH = path.join(ROOT, "config/quality/quality-baseline.json");

// The bounded CI scan covers source, deployment and configuration directories.
// A full directory walk reads node_modules before applying path allowlists and
// has timed out in CI. The staged scan below covers the index across all paths.
export const SECRET_SCAN_DIRS = [
  "src",
  "open-sse",
  "bin",
  "electron",
  "scripts",
  "packages",
  "@omniroute",
  "deploy",
  "docker",
  ".github",
  "config",
  "contrib",
  "examples",
  "skills",
];

// Gitleaks can exit 1 for operational errors. Reserve a distinct code for findings.
const STAGED_FINDINGS_EXIT_CODE = 99;

// ---------------------------------------------------------------------------
// Pure parsing function (exported for tests)
// ---------------------------------------------------------------------------

/** Count findings by rule and file. A clean JSON report can be null or an empty array. */
export function parseGitleaksJson(gitleaksJson) {
  // A null or empty array is a clean scan.
  if (gitleaksJson === null || (Array.isArray(gitleaksJson) && gitleaksJson.length === 0)) {
    return { findingCount: 0, byRule: {}, byFile: {} };
  }

  if (!Array.isArray(gitleaksJson)) {
    return { findingCount: 0, byRule: {}, byFile: {} };
  }

  let findingCount = 0;
  const byRule = {};
  const byFile = {};

  for (const finding of gitleaksJson) {
    if (!finding || typeof finding !== "object") continue;

    findingCount++;

    // Group by the PascalCase RuleID field.
    const ruleId = finding.RuleID ?? finding.ruleId ?? "unknown";
    byRule[ruleId] = (byRule[ruleId] ?? 0) + 1;

    // Group by file.
    const file = String(finding.File ?? finding.file ?? "unknown").replaceAll("\\", "/");
    byFile[file] = (byFile[file] ?? 0) + 1;
  }

  return { findingCount, byRule, byFile };
}

// ---------------------------------------------------------------------------
// Ratchet (direction:down) — exported for tests
// ---------------------------------------------------------------------------

/** An increase over the recorded finding count is a regression. */
export function evaluateSecretsRatchet(current, baseline) {
  return {
    regressed: current > baseline,
    improved: current < baseline,
  };
}

/** Return the configured finding count or null if there is no usable baseline. */
export function readBaselineSecretsValue(baselinePath = BASELINE_PATH) {
  if (!fs.existsSync(baselinePath)) return null;
  let baselineJson;
  try {
    baselineJson = JSON.parse(fs.readFileSync(baselinePath, "utf8"));
  } catch {
    return null;
  }
  const metric = baselineJson?.metrics?.secretFindings;
  if (!metric || typeof metric.value !== "number") return null;
  return metric.value;
}

// ---------------------------------------------------------------------------
// Binary detection
// ---------------------------------------------------------------------------

/** Locate gitleaks on PATH without invoking a shell. */
export function findGitleaks() {
  try {
    const result = spawnSync("which", ["gitleaks"], {
      encoding: "utf8",
      timeout: 5_000,
    });
    if (result.status === 0) {
      return result.stdout.trim();
    }
  } catch {
    // The which command is unavailable.
  }

  // Try the executable directly to check for ENOENT.
  try {
    const result = spawnSync("gitleaks", ["version"], {
      encoding: "utf8",
      timeout: 5_000,
    });
    if (result.error?.code !== "ENOENT") return "gitleaks";
  } catch {
    // noop
  }

  return null;
}

// ---------------------------------------------------------------------------
// One directory scan, with a single retry on timeout (exported for tests)
// ---------------------------------------------------------------------------

// Wall-clock limit for one `gitleaks dir` run. Measured on the Fast Quality Gates job
// (quality.yml, 2026-11-29): every directory but config/ scans in under 7 s; config/ then also
// held the generated test impact map (~630 MB, gitignored, built earlier in the same job) and
// scanned in 83-84 s on a fast runner, ~126 s projected on the slowest runner seen (src/ 1.5x
// slower), past the old 90 s limit. The map is now written to .artifacts/, outside
// SECRET_SCAN_DIRS. 240 s leaves ~1.9x headroom over the old worst case, and two attempts
// (480 s) still fit inside the workflow's 10 min per-gate limit (GATE_TIMEOUT).
export const DEFAULT_DIR_TIMEOUT_MS = 240_000;

// Ceiling for the CHECK_SECRETS_DIR_TIMEOUT_MS override: two attempts at 600 s each already
// exceed the workflow's 10 min GATE_TIMEOUT, so a larger value would only hide a hung scan.
export const MAX_DIR_TIMEOUT_MS = 600_000;

/**
 * The per-directory limit: CHECK_SECRETS_DIR_TIMEOUT_MS when it is a positive integer
 * (milliseconds), capped at MAX_DIR_TIMEOUT_MS; DEFAULT_DIR_TIMEOUT_MS otherwise.
 *
 * @param {Record<string, string | undefined>} env
 * @returns {number}
 */
export function resolveDirTimeoutMs(env = process.env) {
  const value = Number(env.CHECK_SECRETS_DIR_TIMEOUT_MS);
  if (!Number.isInteger(value) || value <= 0) return DEFAULT_DIR_TIMEOUT_MS;
  return Math.min(value, MAX_DIR_TIMEOUT_MS);
}

/** True when execFileSync stopped the child because it ran past its `timeout`. */
export function isTimeoutError(err) {
  return err?.code === "ETIMEDOUT";
}

const formatSeconds = (ms) => `${Math.round(ms / 1000)} s`;

/**
 * Runs `gitleaks dir` on one directory. A run cut by the time limit is retried exactly once;
 * any other outcome (clean scan, findings, crash) is returned as is, without a retry.
 *
 * @returns {{ stdout?: string, err?: any }}
 */
export function runGitleaksDir(gitleaksBin, args, dir, timeoutMs) {
  const attempt = () => {
    try {
      return {
        stdout: execFileSync(gitleaksBin, args, {
          cwd: ROOT,
          encoding: "utf8",
          maxBuffer: 32 * 1024 * 1024,
          timeout: timeoutMs,
        }),
      };
    } catch (err) {
      return { err };
    }
  };
  const first = attempt();
  if (!isTimeoutError(first.err)) return first;
  process.stderr.write(
    `[check-secrets] gitleaks timed out on ${dir} after ${formatSeconds(timeoutMs)}; retrying once\n`
  );
  return attempt();
}

function reportInfraTimeout(dir, timeoutMs, err) {
  const summary =
    `gitleaks timed out twice on '${dir}' (limit ${formatSeconds(timeoutMs)} per attempt): ` +
    "infrastructure timeout, not a secret finding. The scan did not finish, so the gate fails closed.";
  process.stderr.write(`[check-secrets] Could not run gitleaks in '${dir}': ${err.message}\n`);
  process.stderr.write(`[check-secrets] infrastructure timeout: ${summary}\n`);
  if (process.env.GITHUB_ACTIONS === "true") {
    process.stdout.write(`::error title=check-secrets infrastructure timeout::${summary}\n`);
  }
}

// ---------------------------------------------------------------------------
// Main
// ---------------------------------------------------------------------------

function main() {
  const gitleaksBin = findGitleaks();

  if (!gitleaksBin) {
    console.log("secretFindings=SKIP reason=binary-absent");
    if (STAGED || !QUIET) {
      process.stderr.write(
        "[check-secrets] Warning: gitleaks is missing from PATH. Skipping the scan.\n"
      );
    }
    process.exitCode = 0;
    return;
  }

  if (STAGED) {
    process.exitCode = runStagedScan(gitleaksBin);
    return;
  }

  // Scan only source directories present in this checkout.
  const scanDirs = SECRET_SCAN_DIRS.filter((d) => fs.existsSync(path.join(ROOT, d)));

  if (scanDirs.length === 0) {
    // An empty source set completes the advisory scan.
    console.log("secretFindings=0");
    if (!QUIET) {
      process.stderr.write("[check-secrets] No source directories found to scan.\n");
    }
    process.exitCode = 0;
    return;
  }

  if (!QUIET) {
    process.stderr.write(
      `[check-secrets] Running gitleaks with JSON output for ${scanDirs.join(", ")} ...\n`
    );
  }

  // Run once per directory. Gitleaks accepts one path and may otherwise scan the entire checkout.
  const gitleaksJson = [];
  const dirTimeoutMs = resolveDirTimeoutMs();
  for (const dir of scanDirs) {
    const args = [
      "dir",
      dir,
      "--redact=100",
      "--report-format",
      "json",
      "--report-path",
      "-", // write to stdout
      "--no-banner",
    ];
    if (fs.existsSync(GITLEAKS_CONFIG)) {
      args.push("--config", GITLEAKS_CONFIG);
    }

    const { stdout: scanStdout, err } = runGitleaksDir(gitleaksBin, args, dir, dirTimeoutMs);
    let stdout = scanStdout ?? "";
    if (err) {
      // Gitleaks uses exit 1 and a report on stdout to signal findings.
      stdout = err.stdout ? String(err.stdout) : "";
      const stderr = err.stderr ? String(err.stderr) : "";

      if (isTimeoutError(err)) {
        // Both attempts hit the limit: the scan never finished. Fail closed, as before,
        // and say it is an infrastructure timeout rather than a finding.
        reportInfraTimeout(dir, dirTimeoutMs, err);
        process.exit(2);
      } else if (err.status === 1 && stdout.trim()) {
        // Parse the reported findings below.
      } else if (!stdout.trim()) {
        process.stderr.write(
          `[check-secrets] Could not run gitleaks in '${dir}': ${err.message}\n`
        );
        if (stderr) process.stderr.write(`[check-secrets] stderr: ${stderr.slice(0, 500)}\n`);
        process.exit(2);
      }
    }

    if (!stdout.trim() || stdout.trim() === "null") {
      continue; // No findings in this directory.
    }
    let parsed;
    try {
      parsed = JSON.parse(stdout.trim());
    } catch (parseErr) {
      process.stderr.write(
        `[check-secrets] Invalid gitleaks JSON in '${dir}': ${parseErr.message}\n`
      );
      process.stderr.write(
        `[check-secrets] stdout (first 500 characters): ${stdout.slice(0, 500)}\n`
      );
      process.exit(2);
    }
    if (Array.isArray(parsed)) {
      gitleaksJson.push(...parsed);
    }
  }

  if (PRINT_JSON) {
    process.stdout.write(JSON.stringify(gitleaksJson, null, 2) + "\n");
    return;
  }

  const { findingCount, byRule, byFile } = parseGitleaksJson(gitleaksJson);

  // Emit a key-value pair for the metrics collector.
  console.log(`secretFindings=${findingCount}`);

  if (!QUIET) {
    if (findingCount > 0) {
      const topRules = Object.entries(byRule)
        .sort(([, a], [, b]) => b - a)
        .slice(0, 5)
        .map(([r, n]) => `${r}(${n})`)
        .join(", ");
      process.stderr.write(`[check-secrets] Findings: ${findingCount} (top rules: ${topRules})\n`);
      process.stderr.write(
        "[check-secrets] For verified false positives such as test fixtures,\n" +
          "[check-secrets] document the exception under [[allowlists]] in .gitleaks.toml.\n"
      );
    } else {
      process.stderr.write("[check-secrets] No findings.\n");
    }
  }

  // Check the measured value against the baseline.
  applyRatchet(findingCount);
}

function runStagedScan(gitleaksBin) {
  const args = [
    "git",
    "--pre-commit",
    "--staged",
    "--redact=100",
    "--exit-code",
    String(STAGED_FINDINGS_EXIT_CODE),
    "--report-format",
    "json",
    "--report-path",
    "-",
    "--no-banner",
  ];
  if (fs.existsSync(GITLEAKS_CONFIG)) args.push("--config", GITLEAKS_CONFIG);
  args.push(".");

  const { status, signal, error, stdout } = spawnSync(gitleaksBin, args, {
    cwd: ROOT,
    encoding: "utf8",
    maxBuffer: 32 * 1024 * 1024,
    timeout: 60_000,
  });
  if (error || (status !== 0 && status !== STAGED_FINDINGS_EXIT_CODE)) {
    process.stderr.write(
      `[check-secrets --staged] Could not run gitleaks (${error?.code ?? signal ?? status}).\n`
    );
    return 2;
  }

  let findings;
  try {
    findings = JSON.parse(stdout);
  } catch {
    process.stderr.write("[check-secrets --staged] Invalid JSON from gitleaks.\n");
    return 2;
  }
  // Gitleaks versions may report a clean scan as either [] or null.
  findings ??= [];
  if (
    !Array.isArray(findings) ||
    findings.some(
      (item) =>
        typeof item?.File !== "string" ||
        !item.File ||
        typeof item.RuleID !== "string" ||
        !item.RuleID ||
        !Number.isInteger(item.StartLine) ||
        item.StartLine < 1
    ) ||
    (status === STAGED_FINDINGS_EXIT_CODE) !== findings.length > 0
  ) {
    process.stderr.write(
      `[check-secrets --staged] Inconsistent gitleaks report (exit code ${status}).\n`
    );
    return 2;
  }

  const locations = [];
  const warnings = [];
  const blockers = [];
  for (const { File, RuleID, StartLine } of findings) {
    const location = { File: File.replaceAll("\\", "/"), RuleID, StartLine };
    locations.push(location);

    const isDocumentation =
      File === "README.md" ||
      File.startsWith("docs/i18n/") ||
      (File.startsWith("docs/") && File.endsWith(".md"));
    const group = RuleID === "generic-api-key" && isDocumentation ? warnings : blockers;
    group.push(location);
  }
  if (PRINT_JSON) {
    console.log(JSON.stringify(locations, null, 2));
  } else if (!QUIET) {
    console.log(`stagedSecretFindings=${locations.length}`);
  }

  reportStagedFindings("WARNING", warnings);
  reportStagedFindings("BLOCKED", blockers);
  return blockers.length > 0 ? 1 : 0;
}

function reportStagedFindings(label, locations) {
  if (locations.length === 0) return;
  process.stderr.write(
    `[check-secrets] ${label} — ${locations.length} staged secret findings:\n`
  );
  for (const { File, RuleID, StartLine } of locations.slice(0, 20)) {
    process.stderr.write(`  • [${RuleID}] ${File}:${StartLine}\n`);
  }
}

/** With --ratchet, fail if a measured count exceeds the available baseline. */
function applyRatchet(findingCount) {
  if (!RATCHET) {
    if (!QUIET) {
      process.stderr.write(
        "[check-secrets] Advisory scan. Use --ratchet to block regressions.\n"
      );
    }
    process.exitCode = 0;
    return;
  }

  const baselineValue = readBaselineSecretsValue(BASELINE_PATH);
  if (baselineValue === null) {
    if (!QUIET) {
      process.stderr.write(
        "[check-secrets] Missing metrics.secretFindings baseline. Skipping comparison.\n"
      );
    }
    process.exitCode = 0;
    return;
  }

  const { regressed } = evaluateSecretsRatchet(findingCount, baselineValue);
  if (regressed) {
    process.stderr.write(
      `[check-secrets] REGRESSION — ${findingCount} secret findings > baseline ${baselineValue}\n` +
        "  → Remove the new secret or document a verified false positive in .gitleaks.toml.\n" +
        "    Then review metrics.secretFindings in config/quality/quality-baseline.json.\n"
    );
    process.exitCode = 1;
    return;
  }

  if (!QUIET) {
    process.stderr.write(
      `[check-secrets] No regression (${findingCount} findings, baseline ${baselineValue}).\n`
    );
  }
  process.exitCode = 0;
}

if (isMainModule(import.meta.url)) main();
