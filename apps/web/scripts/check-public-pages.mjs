// Fails the build when a page in sitemap.xml would be hard to find, read or share.
// Usage: node scripts/check-public-pages.mjs [dist directory]
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";

const dist = process.argv[2] ?? "dist";
const site = "https://wotoha.ncamoq.com";
const problems = [];
const read = (path) => readFileSync(join(dist, path), "utf8");
// The Worker serves /intro/ at the root while the web app is parked.
const fileFor = (path) => (path === "/" ? "intro/index.html" : path.endsWith("/") ? `${path.slice(1)}index.html` : path.slice(1));
const all = (html, pattern) => [...html.matchAll(pattern)].map((match) => match[1]);
const decode = (text) => text.replace(/&#(\d+);/gu, (_, code) => String.fromCodePoint(Number(code))).replace(/&lt;/gu, "<").replace(/&gt;/gu, ">").replace(/&quot;/gu, '"').replace(/&amp;/gu, "&");
const fontCharacters = new Set(readFileSync(new URL("../src/assets/fonts/noto-sans-jp-intro.chars.txt", import.meta.url), "utf8"));

const paths = all(read("sitemap.xml"), /<loc>([^<]+)<\/loc>/gu).map((loc) => loc.replace(site, ""));
if (!paths.includes("/")) problems.push("sitemap.xml: the home page is missing");
const seen = new Map();

function checkPage(path, file, indexed) {
  const report = (message) => problems.push(`${path}: ${message}`);
  if (!existsSync(join(dist, file))) return report(`${file} does not exist`);
  const html = read(file);
  const one = (name, pattern) => {
    const found = all(html, pattern);
    if (found.length !== 1) report(`expected one ${name}, found ${found.length}`);
    return decode(found[0] ?? "");
  };

  if (!html.includes('<html lang="ja"')) report('<html lang="ja"> is missing');
  const title = one("title", /<title>([^<]*)<\/title>/gu);
  one("h1", /<h1[^>]*>([\s\S]*?)<\/h1>/gu);
  const noindex = /<meta name="robots" content="[^"]*noindex/u.test(html);
  if (noindex === indexed) report(indexed ? "listed in sitemap.xml but noindex" : "must be noindex");

  if (indexed) {
    const description = one("description", /<meta name="description" content="([^"]*)"/gu);
    if (description.length < 50 || description.length > 130) report(`description has ${description.length} characters (50-130)`);
    if (one("canonical", /<link rel="canonical" href="([^"]*)"/gu) !== site + path) report("canonical does not match sitemap.xml");
    for (const [name, value] of Object.entries({ title, description })) {
      if (seen.has(value)) report(`same ${name} as ${seen.get(value)}`);
      seen.set(value, path);
    }
    const shareImage = one("og:image", /<meta property="og:image" content="([^"]*)"/gu);
    if (!existsSync(join(dist, shareImage.replace(site, "")))) report(`og:image ${shareImage} does not exist`);
    try {
      const graph = JSON.parse(one("JSON-LD block", /<script type="application\/ld\+json">([\s\S]*?)<\/script>/gu))["@graph"];
      const ids = new Set(graph.map((node) => node["@id"]));
      JSON.stringify(graph, (key, value) => {
        if (key === "@id" && !ids.has(value)) report(`JSON-LD refers to unknown ${value}`);
        if (key === "image") for (const url of [value].flat()) if (!existsSync(join(dist, url.replace(site, "")))) report(`JSON-LD image ${url} does not exist`);
        return value;
      });
    } catch (error) {
      report(`JSON-LD: ${error.message}`);
    }
  }

  for (const image of html.match(/<img[^>]*>/gu) ?? []) {
    for (const name of ["alt", "width", "height"]) if (!new RegExp(` ${name}="[^"]+"`, "u").test(image)) report(`${name} is missing: ${image.slice(0, 90)}`);
    const sources = [...all(image, / src="([^"]+)"/gu), ...all(image, / srcset="([^"]+)"/gu).flatMap((set) => set.split(", ").map((entry) => entry.split(" ")[0]))];
    for (const source of sources) if (!existsSync(join(dist, source))) report(`image ${source} does not exist`);
  }
  const ids = new Set(all(html, / id="([^"]+)"/gu));
  for (const href of all(html, /<a [^>]*href="([^"]+)"/gu)) {
    if (href.startsWith("#") && !ids.has(href.slice(1))) report(`link to missing ${href}`);
    if (href.startsWith("/") && !existsSync(join(dist, fileFor(href.split("#")[0])))) report(`link to missing ${href}`);
  }
  const text = decode(html.replace(/<(script|style)[\s\S]*?<\/\1>/gu, "").replace(/<[^>]+>/gu, ""));
  const missing = [...new Set(text)].filter((character) => character > "~" && !fontCharacters.has(character));
  if (missing.length) report(`not in the font subset: ${missing.join("")}`);
}

for (const path of paths) checkPage(path, fileFor(path), true);
checkPage("404", "404.html", false);

if (problems.length) {
  console.error(problems.map((problem) => `- ${problem}`).join("\n"));
  process.exit(1);
}
console.log(`Checked ${paths.length} public pages and 404.html.`);
