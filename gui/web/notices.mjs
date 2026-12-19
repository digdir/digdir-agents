// Writes the third-party notices of the GUI's page to standard output: the packages its build bundles, which are the
// ones `npm ci` installs that are not development dependencies, with their licenses and the license files they ship.
// agentctl/notices/third-party-notices.sh adds this to the release's notices. Run `npm ci` first.
//
// It fails on a license that agentctl/notices/about.toml does not accept, as cargo-about does for the Rust
// dependencies, so a new license is a reviewed change there. Fonts may also be under the SIL Open Font License, which
// permits bundling a font with software.

import { readFileSync, readdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const about = readFileSync(join(here, "../../agentctl/notices/about.toml"), "utf8");
const accepted = new Set(
  [...(about.match(/accepted\s*=\s*\[([^\]]*)\]/)?.[1] ?? "").matchAll(/"([^"]+)"/g)].map((match) => match[1]),
);
if (accepted.size === 0) throw new Error("agentctl/notices/about.toml lists no accepted licenses");
const FONT_LICENSE = "OFL-1.1";

const lock = JSON.parse(readFileSync(join(here, "package-lock.json"), "utf8"));
const bundled = Object.entries(lock.packages)
  .filter(([path, entry]) => path !== "" && !entry.dev)
  .map(([path, entry]) => ({
    path,
    name: path.replace(/^.*node_modules\//, ""),
    version: entry.version,
    license: entry.license ?? "UNKNOWN",
  }))
  .sort((left, right) => left.name.localeCompare(right.name));

const refused = bundled.filter(
  ({ name, license }) => !accepted.has(license) && !(license === FONT_LICENSE && name.startsWith("@fontsource/")),
);
if (refused.length > 0) {
  for (const { name, version, license } of refused) console.error(`${name} ${version} is under ${license}`);
  throw new Error("the page bundles packages under licenses agentctl/notices/about.toml does not accept");
}

const lines = [
  "## The GUI's page",
  "",
  "`agent-gui` carries a web page built from these packages, which it serves to the browser.",
  "",
  ...bundled.map(({ name, version, license }) => `- ${name} ${version}: ${license}`),
  "",
  "### License files shipped by the page's packages",
  "",
];
const seen = new Set();
for (const { path, name, version } of bundled) {
  const files = readdirSync(join(here, path)).filter((file) => /^(licen[cs]e|copying|notice)/i.test(file));
  for (const file of files.sort()) {
    const text = readFileSync(join(here, path, file), "utf8").trim();
    if (seen.has(text)) continue;
    seen.add(text);
    lines.push(`#### ${name} ${version}: ${file}`, "", "```text", text, "```", "");
  }
}
process.stdout.write(`${lines.join("\n")}\n`);
