import {
    queryOptions,
    useQueries,
    useQuery,
    useQueryClient,
    useSuspenseQuery,
} from "@tanstack/react-query"
import { useEffect, useRef } from "react"

import type { AssetId, CandleInterval, ChainId, FiatCurrency } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { assetKey, chainMeta, customToken } from "@/lib/chain.ts"
import { holdingsFor } from "@/lib/portfolio.ts"
import type { Holdings } from "@/lib/portfolio.ts"
import { addressQueries } from "@/query/address.ts"
import { chainQueries } from "@/query/chain.ts"
import { useVisibleAssets } from "@/query/token.ts"
import { setPriceHistory, setPrices, useFiatCurrency } from "@/store.ts"

const PRICE_CHART_REFRESH_MS = 300_000

const CHART_PREFETCH_CONCURRENCY = 4

export const moneyKeys = {
    root: ["money"] as const,
}

export const moneyQueries = {
    balances: () =>
        queryOptions({
            queryKey: [...moneyKeys.root, "balances"] as const,
            queryFn: () => ipc.listBalances(),
        }),

    totals: () =>
        queryOptions({
            queryKey: [...moneyKeys.root, "totals"] as const,
            queryFn: () => ipc.listBalanceTotals(),
        }),

    priceChart: (asset: AssetId, interval: CandleInterval, currency: FiatCurrency) =>
        queryOptions({
            queryKey: ["price-chart", assetKey(asset), interval, currency] as const,
            queryFn: () => ipc.getPriceChart(asset, interval),
            staleTime: PRICE_CHART_REFRESH_MS,
            refetchInterval: PRICE_CHART_REFRESH_MS,
        }),
}

export function useHoldings(): readonly Holdings[] {
    const chains = useSuspenseQuery(chainQueries.enabled())
    const totals = useSuspenseQuery(moneyQueries.totals())
    return chains.data.map((chain) => holdingsFor(chain, totals.data))
}

export function useHasUnreadBalances(only?: ChainId): boolean {
    const enabledChains = useSuspenseQuery(chainQueries.enabled()).data
    const chains = only === undefined ? enabledChains : [only]
    const balances = useQuery(moneyQueries.balances()).data ?? []
    const loadingChains = useQuery(chainQueries.loading()).data ?? {}
    const lists = useQueries({ queries: chains.map((chain) => addressQueries.list(chain)) })
    const isScanning = chains.some(
        (chain) => chainMeta(chain).hasSubaddresses && Object.hasOwn(loadingChains, chain),
    )
    const rows = lists.flatMap((list) => list.data ?? [])
    return (
        isScanning || rows.some((row) => balances.every((balance) => balance.addressId !== row.id))
    )
}

export function usePriceChartPrefetch(chain: ChainId): (interval: CandleInterval) => void {
    const client = useQueryClient()
    const currency = useFiatCurrency()
    const assets = useVisibleAssets(chain)
    const queueRef = useRef<(() => Promise<unknown>)[]>([])
    const workerCountRef = useRef(0)

    useEffect(
        () => () => {
            queueRef.current = []
        },
        [chain],
    )

    async function drain(): Promise<void> {
        const next = queueRef.current.shift()
        if (next === undefined) {
            workerCountRef.current -= 1
            return
        }
        try {
            await next()
        } catch {}
        await drain()
    }

    return (interval) => {
        const charted = assets.filter((asset) => customToken(asset) === null)
        queueRef.current = charted.map(
            (asset) => () =>
                client.query({
                    ...moneyQueries.priceChart(asset, interval, currency),
                    gcTime: PRICE_CHART_REFRESH_MS,
                    retry: false,
                }),
        )
        while (workerCountRef.current < CHART_PREFETCH_CONCURRENCY && queueRef.current.length > 0) {
            workerCountRef.current += 1
            void drain()
        }
    }
}

export async function loadPrices(): Promise<void> {
    try {
        await Promise.all([
            ipc.listPrices().then(setPrices),
            ipc.listPriceHistory().then(setPriceHistory),
        ])
    } catch {}
}
