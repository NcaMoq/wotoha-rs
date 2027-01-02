// The single source for the public pages: head tags, structured data and sitemap.xml are built from it.
export const SITE = "https://wotoha.ncamoq.com";
export const INVITE_URL = "https://discord.com/oauth2/authorize?client_id=1238488423208063107";

export interface PublicPage {
  path: string;
  title: string;
  description: string;
  /** Japan dates (YYYY-MM-DD). Change `modified` when the visible content changes. */
  published: string;
  modified: string;
  /** Name in the breadcrumb trail. The home page has none. */
  crumb?: string;
  /** Marks the page up as an article. */
  article?: boolean;
  /** Share image under public/. The first one is also og:image. */
  images?: { src: string; width: number; height: number }[];
  imageAlt?: string;
}

export const publicPages = {
  home: {
    path: "/",
    title: "音葉 | 無料で使える日本語の Discord 音楽Bot",
    description: "音葉は、日本語で使える無料の Discord 音楽Botです。YouTube やニコニコ動画の URL、手持ちの mp3・mp4 をボイスチャンネルで再生できます。曲と曲を自然につなぐ AutoMix も使えます。",
    published: "2027-01-02",
    modified: "2027-01-02",
  },
  guide: {
    path: "/guide/",
    title: "【Discord】音楽Bot「音葉」の入れ方と使い方【スマホ対応】",
    description: "Discord の音楽Bot の入れ方と使い方を、画面つきで紹介します。無料で日本語対応の「音葉」を例に、スマホでの入れ方、YouTube の曲の流し方、コマンド一覧、止め方、ループ、流れないときの直し方まで分かります。",
    published: "2027-01-02",
    modified: "2027-01-02",
    crumb: "入れ方と使い方",
    article: true,
    images: [
      { src: "/guide/cover-16x9.jpg", width: 1280, height: 720 },
      { src: "/guide/cover-4x3.jpg", width: 1200, height: 900 },
      { src: "/guide/cover-1x1.jpg", width: 1200, height: 1200 },
    ],
    imageAlt: "Discord 音楽Bot「音葉」の入れ方と使い方",
  },
  faq: {
    path: "/faq/",
    title: "音葉の Q&A（よくある質問） | Discord 音楽Bot",
    description: "Discord 音楽Bot「音葉」のよくある質問と答えです。料金、音が出ないときの確認、同じ曲の繰り返し、保存する情報についてまとめました。",
    published: "2027-01-02",
    modified: "2027-01-02",
    crumb: "Q&A",
  },
} satisfies Record<string, PublicPage>;

export const japaneseDate = (date: string) => {
  const [year, month, day] = date.split("-").map(Number);
  return `${year}年${month}月${day}日`;
};

const isoDate = (date: string) => `${date}T00:00:00+09:00`;
const organizationId = `${SITE}/#organization`;
const websiteId = `${SITE}/#website`;
const appId = `${SITE}/#app`;

/** One linked JSON-LD graph per page. */
export function structuredData(page: PublicPage) {
  const url = SITE + page.path;
  const pageId = `${url}#page`;
  const graph: Record<string, unknown>[] = [
    { "@type": "Organization", "@id": organizationId, name: "音葉", url: `${SITE}/`, logo: `${SITE}/wotoha-icon-512.png`, sameAs: ["https://github.com/ncamoq/wotoha-rs"] },
    { "@type": "WebSite", "@id": websiteId, name: "音葉", alternateName: ["Wotoha", "音葉 Discord 音楽Bot"], url: `${SITE}/`, inLanguage: "ja", publisher: { "@id": organizationId } },
    {
      "@type": "SoftwareApplication",
      "@id": appId,
      name: "音葉",
      alternateName: "Wotoha",
      applicationCategory: "MultimediaApplication",
      operatingSystem: "Discord",
      inLanguage: "ja",
      url: `${SITE}/`,
      image: `${SITE}/wotoha-icon-512.png`,
      description: publicPages.home.description,
      installUrl: INVITE_URL,
      offers: { "@type": "Offer", price: "0", priceCurrency: "JPY" },
      publisher: { "@id": organizationId },
    },
    {
      "@type": "WebPage",
      "@id": pageId,
      url,
      name: page.title,
      description: page.description,
      inLanguage: "ja",
      isPartOf: { "@id": websiteId },
      about: { "@id": appId },
      dateModified: isoDate(page.modified),
      ...(page.crumb && { breadcrumb: { "@id": `${url}#breadcrumb` } }),
    },
  ];
  if (page.article) {
    graph.push({
      "@type": "Article",
      headline: page.title,
      description: page.description,
      inLanguage: "ja",
      mainEntityOfPage: { "@id": pageId },
      image: page.images?.map((image) => SITE + image.src),
      datePublished: isoDate(page.published),
      dateModified: isoDate(page.modified),
      author: { "@type": "Organization", "@id": organizationId, name: "音葉", url: `${SITE}/` },
      publisher: { "@id": organizationId },
      about: { "@id": appId },
    });
  }
  if (page.crumb) {
    graph.push({
      "@type": "BreadcrumbList",
      "@id": `${url}#breadcrumb`,
      itemListElement: [
        { "@type": "ListItem", position: 1, name: "音葉", item: `${SITE}/` },
        { "@type": "ListItem", position: 2, name: page.crumb, item: url },
      ],
    });
  }
  return JSON.stringify({ "@context": "https://schema.org", "@graph": graph }).replace(/</gu, "\\u003c");
}
