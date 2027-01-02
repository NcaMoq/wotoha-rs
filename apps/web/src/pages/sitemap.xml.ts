import type { APIRoute } from "astro";
import { SITE, publicPages, type PublicPage } from "../lib/public-pages";

export const GET: APIRoute = () => {
  const urls = Object.values<PublicPage>(publicPages).map((page) => [
    "  <url>",
    `    <loc>${SITE}${page.path}</loc>`,
    `    <lastmod>${page.modified}</lastmod>`,
    ...(page.images ?? []).slice(0, 1).map((image) => `    <image:image><image:loc>${SITE}${image.src}</image:loc></image:image>`),
    "  </url>",
  ].join("\n"));
  return new Response(`<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9" xmlns:image="http://www.google.com/schemas/sitemap-image/1.1">
${urls.join("\n")}
</urlset>
`, { headers: { "Content-Type": "application/xml; charset=utf-8" } });
};
