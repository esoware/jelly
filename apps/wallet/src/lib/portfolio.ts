import type {
    AssetId,
    AssetTotal,
    BalanceRecord,
    ChainId,
    FiatCurrency,
    HeldReason,
} from "@/ipc/bindings.gen.ts"
import { isZeroAmount } from "@/lib/amount.ts"
import { assetChain, assetDecimals, isSameAsset, nativeAsset } from "@/lib/chain.ts"
import { fiatValue, isPriceStale, priceForAsset } from "@/lib/fiat.ts"
import type { Prices } from "@/lib/fiat.ts"

export const HELD_TITLES: Record<HeldReason, string> = {
    confirming: "Confirming",
    maturing: "Locked",
    with_tokens: "Unavailable",
    sending: "Sending",
    reserve: "Reserved",
    staked: "Staked",
    other_account: "Unavailable",
}

export const HELD_LABELS: Record<HeldReason, string> = {
    confirming: "waiting for confirmations",
    maturing: "locked by the network for some blocks",
    with_tokens: "on coins with tokens, which Jelly never spends",
    sending: "being sent",
    reserve: "kept as the account reserve",
    staked: "staked",
    other_account: "in another token account, which Jelly cannot send from",
}

export function spendableAmount({ amount, held }: BalanceRecord): bigint {
    return held.reduce((left, entry) => left - BigInt(entry.amount), BigInt(amount))
}

const TENTHS_PER_PERCENT = 10n

const TENTHS_PER_WHOLE = 1000n

export interface Holdings extends AssetTotal {
    chain: ChainId
    isUnread: boolean
    tokens: readonly AssetTotal[]
}

export function holdingsFor(chains: readonly ChainId[], totals: readonly AssetTotal[]): Holdings[] {
    const totalsByChain = Map.groupBy(totals, (row) => assetChain(row.asset))
    return chains.map((chain) => {
        const rows = totalsByChain.get(chain) ?? []
        const native = rows.find((row) => row.asset.kind === "native") ?? null
        return {
            chain,
            asset: nativeAsset(chain),
            amount: native?.amount ?? "0",
            held: native?.held ?? [],
            isUnread: native === null,
            tokens: rows.filter((row) => row.asset.kind === "token"),
        }
    })
}

export function positionOf(holdings: Holdings, asset: AssetId): AssetTotal {
    const held = [holdings, ...holdings.tokens].find((position) =>
        isSameAsset(position.asset, asset),
    )
    return held ?? { asset, amount: "0", held: [] }
}

export type AddressBalances = ReadonlyMap<number, readonly BalanceRecord[]>

export function groupBalances(balances: readonly BalanceRecord[]): AddressBalances {
    return Map.groupBy(balances, (row) => row.addressId)
}

export function addressBalance(
    balances: AddressBalances,
    addressId: number,
    asset: AssetId,
): BalanceRecord | undefined {
    return balances.get(addressId)?.find((row) => isSameAsset(row.asset, asset))
}

export function holdsFunds(
    balances: readonly BalanceRecord[],
    addressIds: readonly number[],
): boolean {
    return balances.some((row) => addressIds.includes(row.addressId) && !isZeroAmount(row.amount))
}

export interface AssetValue extends Omit<AssetTotal, "held"> {
    value: bigint
    isPriced: boolean
    isStale: boolean
}

export interface Allocation {
    currency: FiatCurrency
    assets: readonly AssetValue[]
    total: bigint
    hasUnpriced: boolean
    isStale: boolean
}

export function allocate(holdings: readonly Holdings[], prices: Prices): Allocation {
    const assets = holdings
        .flatMap((entry) => [entry, ...entry.tokens])
        .filter((position) => !isZeroAmount(position.amount))
        .map(({ asset, amount }): AssetValue => {
            const value = fiatValue(amount, assetDecimals(asset), priceForAsset(asset, prices))
            return {
                asset,
                amount,
                value: value ?? 0n,
                isPriced: value !== null,
                isStale: value !== null && isPriceStale(asset, prices),
            }
        })
        .toSorted((a, b) => {
            if (a.value === b.value) {
                return 0
            }
            return a.value > b.value ? -1 : 1
        })
    return {
        currency: prices.currency,
        assets,
        total: assets.reduce((sum, entry) => sum + entry.value, 0n),
        hasUnpriced: assets.some((entry) => !entry.isPriced),
        isStale: assets.some((entry) => entry.isStale),
    }
}

interface SliceWeight {
    asset: AssetId
    weight: number
}

export function sliceWeights(allocation: Allocation): SliceWeight[] {
    return allocation.assets
        .filter((entry) => entry.value > 0n)
        .map(({ asset, value }) => ({
            asset,
            weight: Math.max(1, Number((value * TENTHS_PER_WHOLE) / allocation.total)),
        }))
}

export function formatShare(part: bigint, whole: bigint): string {
    if (part <= 0n || whole <= 0n) {
        return "0%"
    }
    const tenths = (part * TENTHS_PER_WHOLE * 2n + whole) / (whole * 2n)
    if (tenths === 0n) {
        return "<0.1%"
    }
    const percent = (tenths / TENTHS_PER_PERCENT).toString()
    const fraction = tenths % TENTHS_PER_PERCENT
    return fraction === 0n ? `${percent}%` : `${percent}.${fraction.toString()}%`
}
