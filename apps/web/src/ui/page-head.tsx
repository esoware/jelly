import type { Page } from "@/lib/pages.ts"
import { SITE_URL } from "@/lib/site.ts"

export function PageHead({ page }: { page: Page }) {
    const url = `${SITE_URL}${page.path}`

    return (
        <>
            <title>{page.title}</title>
            <meta property="og:title" content={page.title} />
            <meta name="twitter:title" content={page.title} />
            <meta name="description" content={page.description} />
            <meta property="og:description" content={page.description} />
            <meta name="twitter:description" content={page.description} />
            <meta property="og:url" content={url} />
            <meta name="twitter:url" content={url} />
            <link rel="canonical" href={url} />
            <link rel="alternate" hrefLang="x-default" href={url} />
        </>
    )
}
