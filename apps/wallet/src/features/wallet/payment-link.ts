import type { AmountInput } from "@/features/wallet/send-state.ts"
import type { Amount, AssetId, ChainId, PaymentRequest, WalletTokens } from "@/ipc/bindings.gen.ts"
import { nativeAsset } from "@/lib/chain.ts"
import { truncateMiddle } from "@/lib/format.ts"
import type { Parsed } from "@/lib/format.ts"
import { tokenEntries } from "@/lib/token.ts"

interface AssetChoice {
    asset: AssetId
    fromIds: readonly number[] | null
}

export interface PaymentLink {
    earlierChoice: AssetChoice | null
    fromIds: readonly number[] | null
    amount: Amount | null
    amountInput: AmountInput | null
    isInUnits: boolean
    expiresAtUnixSecs: number | null
}

export function hasLinkParts(request: PaymentRequest): boolean {
    return (
        request.asset !== null ||
        request.amount !== null ||
        request.destinationTag !== null ||
        request.comment !== null ||
        request.expiresAtUnixSecs !== null
    )
}

const CONTRACT_HEAD_CHARS = 6
const CONTRACT_TAIL_CHARS = 4

export function linkedAsset(
    { asset }: PaymentRequest,
    chain: ChainId,
    tokens: WalletTokens,
): Parsed<AssetId | null> {
    if (asset === null || asset.kind === "native") {
        return { isOk: true, value: asset === null ? null : nativeAsset(chain) }
    }
    const entry = tokenEntries(chain, tokens).find((token) => token.contract === asset.contract)
    if (entry === undefined) {
        const contract = truncateMiddle(asset.contract, CONTRACT_HEAD_CHARS, CONTRACT_TAIL_CHARS)
        return {
            isOk: false,
            error: `This link asks for a token that this wallet does not have. Add ${contract} under Manage tokens first.`,
        }
    }
    return entry.isHidden
        ? {
              isOk: false,
              error: `This link asks for ${entry.symbol}, which is hidden. Show it under Manage tokens first.`,
          }
        : { isOk: true, value: entry.asset }
}
