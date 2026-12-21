import { queryOptions, skipToken, useSuspenseQuery } from "@tanstack/react-query"

import type { AssetId, ChainId, TokenHit, WalletTokens } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { installCustomTokens } from "@/lib/chain.ts"
import { visibleAssets } from "@/lib/token.ts"

const NAME_ORDER = new Intl.Collator(undefined, { sensitivity: "base", numeric: true })

const SEARCH_STALE_MS = 60_000
const LOOKUP_GC_MS = 300_000

export const tokenKeys = {
    root: ["tokens"] as const,
}

export const tokenQueries = {
    all: () =>
        queryOptions({
            queryKey: tokenKeys.root,
            queryFn: async (): Promise<WalletTokens> => {
                const tokens = await ipc.listTokens()
                const custom = tokens.custom.toSorted((a, b) => NAME_ORDER.compare(a.name, b.name))
                installCustomTokens(custom)
                return { ...tokens, custom }
            },
        }),

    search: (chain: ChainId, term: string) =>
        queryOptions({
            queryKey: ["token-search", chain, term] as const,
            queryFn: term === "" ? skipToken : () => ipc.searchTokens(chain, term),
            staleTime: SEARCH_STALE_MS,
            gcTime: LOOKUP_GC_MS,
            retry: false,
        }),

    logo: (chain: ChainId, contract: string, hasLogo: boolean) =>
        queryOptions({
            queryKey: ["token-logo", chain, contract] as const,
            queryFn: hasLogo ? () => ipc.getTokenLogo(chain, contract) : skipToken,
            gcTime: LOOKUP_GC_MS,
            retry: false,
        }),

    inspection: (chain: ChainId, hit: TokenHit) =>
        queryOptions({
            queryKey: ["token-inspection", chain, hit.contract] as const,
            queryFn: () => ipc.inspectToken(chain, hit.contract, hit.name, hit.symbol),
            staleTime: 0,
            gcTime: 0,
            retry: false,
        }),

    listing: (chain: ChainId, contract: string) =>
        queryOptions({
            queryKey: ["token-listing", chain, contract] as const,
            queryFn: () => ipc.getTokenListing(chain, contract),
            gcTime: LOOKUP_GC_MS,
            retry: false,
        }),
}

export function useVisibleAssets(chain: ChainId): readonly AssetId[] {
    const tokens = useSuspenseQuery(tokenQueries.all())
    return visibleAssets(chain, tokens.data)
}
