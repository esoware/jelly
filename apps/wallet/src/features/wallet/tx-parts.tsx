import { Donut } from "@/features/wallet/donut.tsx"
import type { DonutSlice } from "@/features/wallet/donut.tsx"
import type { ChainId, FiatCurrency, TxEntry } from "@/ipc/bindings.gen.ts"
import { amountToBigInt } from "@/lib/amount.ts"
import { assetDecimals, chainMeta } from "@/lib/chain.ts"
import { appendClassName } from "@/lib/class-name.ts"
import { fiatValue, isPriceStale, priceForAsset } from "@/lib/fiat.ts"
import type { Prices } from "@/lib/fiat.ts"
import { dayKey } from "@/lib/format.ts"
import {
    directionSign,
    isAmountUnknown,
    shownAmount,
    shownDirection,
    txProgress,
} from "@/lib/tx.ts"
import { useHistoricalPrice, usePrices } from "@/store.ts"
import { TooltipText } from "@/ui/tooltip.tsx"
import { CryptoAmount } from "@/widgets/amounts.tsx"

interface TxFiatValues {
    currency: FiatCurrency
    currentValue: bigint | null
    historicalValue: bigint | null
    isCurrentStale: boolean
}

export function pastDayOf(row: TxEntry, prices: Prices): number | null {
    const isPast =
        row.confirmations > 0 &&
        row.timestampUnixSecs !== null &&
        row.timestampUnixSecs < prices.judgedAtUnixSecs &&
        dayKey(row.timestampUnixSecs) !== dayKey(prices.judgedAtUnixSecs)
    return isPast ? row.timestampUnixSecs : null
}

export function useTxFiat(row: TxEntry): TxFiatValues {
    const prices = usePrices()
    const historicalPrice = useHistoricalPrice(row.asset, prices.currency, pastDayOf(row, prices))
    const raw = isAmountUnknown(row) ? null : amountToBigInt(shownAmount(row))
    const signed = raw === null ? null : raw * directionSign(shownDirection(row))
    const decimals = assetDecimals(row.asset)

    return {
        currency: prices.currency,
        currentValue: fiatValue(signed, decimals, priceForAsset(row.asset, prices)),
        historicalValue: fiatValue(signed, decimals, historicalPrice),
        isCurrentStale: isPriceStale(row.asset, prices),
    }
}

interface TxAmountProps {
    row: TxEntry
    className?: string | undefined
}

export function TxAmount({ row, className }: TxAmountProps) {
    if (isAmountUnknown(row)) {
        return <span className={appendClassName("text-fg-faint", className)}>Amount pending</span>
    }
    return (
        <CryptoAmount
            amount={shownAmount(row)}
            asset={row.asset}
            direction={shownDirection(row)}
            className={className}
        />
    )
}

const MAX_STEP_SLICES = 6
const CONFIRMED_COLOR = "var(--color-ok)"
const REMAINING_COLOR = "var(--color-edge)"

function progressSlices(confirmations: number, settled: number): DonutSlice[] {
    if (settled > MAX_STEP_SLICES) {
        return [
            { id: "confirmed", weight: confirmations, color: CONFIRMED_COLOR },
            { id: "remaining", weight: settled - confirmations, color: REMAINING_COLOR },
        ]
    }
    return Array.from({ length: settled }, (_, step) => ({
        id: String(step),
        weight: 1,
        color: step < confirmations ? CONFIRMED_COLOR : REMAINING_COLOR,
    }))
}

interface ConfirmationMarkProps {
    chain: ChainId
    confirmations: number
}

export function ConfirmationMark({ chain, confirmations }: ConfirmationMarkProps) {
    const progress = txProgress(chain, confirmations)
    if (progress === "confirmed") {
        return null
    }
    const settled = chainMeta(chain).settledConfirmations
    return (
        <TooltipText
            content={
                progress === "pending"
                    ? "Not in a block yet"
                    : `${String(confirmations)} of ${String(settled)} confirmations`
            }
            render={<span className="flex shrink-0 self-center" />}
        >
            {progress === "pending" ? (
                <span className="size-icon-sm animate-pulse rounded-full border-2 border-warn motion-reduce:animate-none" />
            ) : (
                <Donut
                    slices={progressSlices(confirmations, settled)}
                    size="pie"
                    className="size-icon-sm"
                />
            )}
        </TooltipText>
    )
}
