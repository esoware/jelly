import { infiniteQueryOptions, queryOptions, skipToken } from "@tanstack/react-query"

import type {
    FeeSelection,
    PendingChange,
    TxId,
    TxPage,
    TxQuery,
    TxRequest,
} from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { isPendingSend } from "@/lib/tx.ts"

const QUOTE_STALE_MS = 20_000
const QUOTE_GC_MS = 60_000

const PENDING_REFRESH_MS = 60_000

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

function pendingRefresh(pages: readonly TxPage[]): number | false {
    return pages.some((page) => page.rows.some(isPendingSend)) ? PENDING_REFRESH_MS : false
}

export type QuoteTarget =
    | { kind: "send"; request: TxRequest | null }
    | { kind: "change"; txid: TxId; change: PendingChange }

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
            refetchInterval: ({ state }) =>
                state.data === undefined ? false : pendingRefresh([state.data]),
        }),

    pendingSends: (addressIds: readonly number[]) =>
        queryOptions({
            queryKey: [...txKeys.root, "pending-sends", addressIds] as const,
            queryFn: () => ipc.hasPendingSends([...addressIds]),
            staleTime: 0,
        }),

    stream: (query: TxQuery) =>
        infiniteQueryOptions({
            queryKey: [...txKeys.root, "stream", query] as const,
            queryFn: ({ pageParam }: { pageParam: string | null }) =>
                ipc.listTxs({ ...query, cursor: pageParam }),
            initialPageParam: null,
            getNextPageParam: (page: TxPage): string | null => page.nextCursor,
            refetchInterval: ({ state }) => pendingRefresh(state.data?.pages ?? []),
        }),

    quote: (target: QuoteTarget, fee: FeeSelection | null) =>
        queryOptions({
            queryKey: [...txKeys.quotes, target, fee] as const,
            queryFn: quoteFn(target, fee),
            retry: false,
            staleTime: QUOTE_STALE_MS,
            gcTime: QUOTE_GC_MS,
        }),
}
