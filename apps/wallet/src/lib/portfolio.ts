import type {
    AddressRecord,
    Amount,
    AssetId,
    AssetTotal,
    BalanceRecord,
    ChainId,
    FiatCurrency,
    HeldAmount,
    HeldReason,
} from "@/ipc/bindings.gen.ts"
import { isZeroAmount } from "@/lib/amount.ts"
import { assetChain, assetDecimals, assetKey, isSameAsset, nativeAsset } from "@/lib/chain.ts"
import { fiatValue, isPriceStale, priceForAsset } from "@/lib/fiat.ts"
import type { Prices } from "@/lib/fiat.ts"

interface Position {
    asset: AssetId
    amount: Amount | null
    held: readonly HeldAmount[]
}

interface HeldCopy {
    label: string
    explanation: string
}

export const HELD_COPY: Record<HeldReason, HeldCopy> = {
    confirming: {
        label: "confirming",
        explanation:
            "You can spend this once the payment that brought it has enough confirmations.",
    },
    maturing: {
        label: "maturing",
        explanation: "The network locks these coins for a number of blocks.",
    },
    with_tokens: {
        label: "on coins with tokens",
        explanation: "These coins also hold tokens, so Jelly never spends them.",
    },
    sending: {
        label: "being sent",
        explanation: "A payment that is on its way takes this.",
    },
    reserve: {
        label: "in reserve",
        explanation: "The network asks the account to keep this.",
    },
    staked: {
        label: "staked",
        explanation: "Unstake this in the wallet you staked it with to spend it.",
    },
}

export function spendableAmount({ amount, held }: Pick<BalanceRecord, "amount" | "held">): bigint {
    return held.reduce((left, entry) => left - BigInt(entry.amount), BigInt(amount))
}

const WEIGHT_SCALE = 1_000_000n

const TENTHS_PER_PERCENT = 10n

const TENTHS_PER_WHOLE = 1000n

export interface Holdings extends Position {
    chain: ChainId
    tokens: readonly AssetTotal[]
}

export function holdingsFor(chain: ChainId, totals: readonly AssetTotal[]): Holdings {
    const asset = nativeAsset(chain)
    const native = totals.find((row) => isSameAsset(row.asset, asset)) ?? null
    return {
        chain,
        asset,
        amount: native?.amount ?? null,
        held: native?.held ?? [],
        tokens: totals.filter(
            (row) => row.asset.kind === "token" && assetChain(row.asset) === chain,
        ),
    }
}

export function positionOf(holdings: Holdings, asset: AssetId): Position {
    const held = [holdings, ...holdings.tokens].find((position) =>
        isSameAsset(position.asset, asset),
    )
    return held ?? { asset, amount: holdings.amount === null ? null : "0", held: [] }
}

export function addressBalance(
    balances: readonly BalanceRecord[],
    addressId: number,
    asset: AssetId,
): BalanceRecord | undefined {
    return balances.find((row) => row.addressId === addressId && isSameAsset(row.asset, asset))
}

export function balancesByAddress(
    balances: readonly BalanceRecord[],
    asset: AssetId,
): ReadonlyMap<number, BalanceRecord> {
    const key = assetKey(asset)
    return new Map(
        balances.filter((row) => assetKey(row.asset) === key).map((row) => [row.addressId, row]),
    )
}

type LoadingChains = Partial<Record<ChainId, number | null>>

export type BalanceCoverage = "pending" | "no_addresses" | "none" | "some" | "all"

export function balanceCoverage(
    rows: readonly AddressRecord[],
    balances: readonly BalanceRecord[],
    loadingChains: LoadingChains,
): BalanceCoverage {
    if (rows.length === 0) {
        return "no_addresses"
    }
    const readIds = new Set(
        balances.filter((row) => row.asset.kind === "native").map((row) => row.addressId),
    )
    const readRows = rows.filter(
        (row) =>
            readIds.has(row.id) && (row.chain !== "monero" || loadingChains.monero === undefined),
    )
    if (readRows.length === rows.length) {
        return "all"
    }
    return readRows.length === 0 ? "none" : "some"
}

export function canSpendAsset(
    balances: readonly BalanceRecord[],
    addressId: number,
    asset: AssetId,
): boolean {
    const balance = addressBalance(balances, addressId, asset)
    return balance !== undefined && !isZeroAmount(spendableAmount(balance))
}

export function holdsFunds(
    balances: readonly BalanceRecord[],
    addressIds: readonly number[],
): boolean {
    return balances.some((row) => addressIds.includes(row.addressId) && !isZeroAmount(row.amount))
}

export interface AssetValue extends Pick<AssetTotal, "asset" | "amount"> {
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
        .flatMap(({ asset, amount, tokens }) => [
            ...(amount === null ? [] : [{ asset, amount }]),
            ...tokens,
        ])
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
            weight: Math.max(1, Number((value * WEIGHT_SCALE) / allocation.total)),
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
