import { queryOptions } from "@tanstack/react-query"

import type { AssetId, CandleInterval, FiatCurrency } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { assetKey } from "@/lib/chain.ts"
import { setPriceHistory, setPrices } from "@/store.ts"

export const PRICE_CHART_REFRESH_MS = 300_000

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

export async function loadPrices(): Promise<void> {
    try {
        await Promise.all([
            ipc.listPrices().then(setPrices),
            ipc.listPriceHistory().then(setPriceHistory),
        ])
    } catch {}
}
