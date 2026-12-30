import { infiniteQueryOptions, queryOptions, skipToken } from "@tanstack/react-query"

import type {
    ChainId,
    FeeSelection,
    PendingChange,
    TxId,
    TxPage,
    TxQuery,
    TxRequest,
} from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { assetChain } from "@/lib/chain.ts"

const QUOTE_STALE_MS = 20_000
const QUOTE_GC_MS = 60_000

type TxPageFilters = Pick<TxQuery, "chain"> &
    Partial<Pick<TxQuery, "asset" | "addressId" | "txid" | "direction" | "search">>

export function txPageQuery(filters: TxPageFilters): TxQuery {
    return {
        chain: filters.chain,
        asset: filters.asset ?? null,
        addressId: filters.addressId ?? null,
        txid: filters.txid ?? null,
        direction: filters.direction ?? null,
        search: filters.search ?? null,
        cursor: null,
    }
}

export type QuoteTarget =
    | { kind: "send"; request: TxRequest | null }
    | { kind: "change"; txid: TxId; change: PendingChange }

function quoteChain(target: QuoteTarget): ChainId | null {
    switch (target.kind) {
        case "change": {
            return target.txid.chain
        }
        case "send": {
            return target.request === null ? null : assetChain(target.request.asset)
        }
    }
}

function quoteFn(target: QuoteTarget, fee: FeeSelection | null) {
    if (fee === null) {
        return skipToken
    }
    switch (target.kind) {
        case "change": {
            return () => ipc.quoteChange(target.txid, target.change, fee)
        }
        case "send": {
            const { request } = target
            return request === null ? skipToken : () => ipc.quoteFees({ ...request, fee })
        }
    }
}

export const txKeys = {
    root: ["txs"] as const,
    quotes: ["fee-quotes"] as const,
}

export const txQueries = {
    page: (query: TxQuery) =>
        queryOptions({
            queryKey: [...txKeys.root, "page", query] as const,
            queryFn: () => ipc.listTxs(query),
        }),

    pendingSends: (addressIds: readonly number[]) =>
        queryOptions({
            queryKey: [...txKeys.root, "pending-sends", addressIds] as const,
            queryFn: () => ipc.hasPendingSends([...addressIds]),
        }),

    stream: (query: TxQuery) =>
        infiniteQueryOptions({
            queryKey: [...txKeys.root, "stream", query] as const,
            queryFn: ({ pageParam }: { pageParam: string | null }) =>
                ipc.listTxs({ ...query, cursor: pageParam }),
            initialPageParam: null,
            getNextPageParam: (page: TxPage): string | null => page.nextCursor,
        }),

    quote: (target: QuoteTarget, fee: FeeSelection | null) =>
        queryOptions({
            queryKey: [...txKeys.quotes, quoteChain(target), target, fee] as const,
            queryFn: quoteFn(target, fee),
            retry: false,
            staleTime: QUOTE_STALE_MS,
            gcTime: QUOTE_GC_MS,
        }),
}
