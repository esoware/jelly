import type { AssetId, ChainId, Token, TokenRecord, WalletTokens } from "@/ipc/bindings.gen.ts"
import {
    assetContract,
    assetDecimals,
    assetKey,
    assetName,
    assetSymbol,
    nativeAsset,
    shippedAssets,
    tokenKey,
} from "@/lib/chain.ts"

const INDEX_NAMES: Partial<Record<ChainId, string>> = { ton: "STON.fi", tron: "DexScreener" }

export function tokenIndexName(chain: ChainId): string {
    return INDEX_NAMES[chain] ?? "Relay"
}

export interface TokenEntry {
    key: string
    asset: AssetId
    token: Token
    chain: ChainId
    contract: string
    decimals: number
    name: string
    symbol: string
    record: TokenRecord | null
    isHidden: boolean
}

export function tokenEntries(chain: ChainId, tokens: WalletTokens): TokenEntry[] {
    const hiddenKeys = new Set(tokens.hidden.map((token) => tokenKey(token)))
    const listed = shippedAssets(chain).flatMap((asset): TokenEntry[] => {
        const contract = assetContract(asset)
        if (asset.kind !== "token" || contract === null) {
            return []
        }
        const key = assetKey(asset)
        return [
            {
                key,
                asset,
                token: asset.value,
                chain,
                contract,
                decimals: assetDecimals(asset),
                name: assetName(asset),
                symbol: assetSymbol(asset),
                record: null,
                isHidden: hiddenKeys.has(key),
            },
        ]
    })
    const custom = tokens.custom
        .filter((record) => record.token.chain === chain)
        .map((record): TokenEntry => {
            const { token, name, symbol } = record
            const key = tokenKey(token)
            return {
                key,
                asset: { kind: "token", value: token },
                token,
                chain,
                contract: token.contract,
                decimals: token.decimals,
                name,
                symbol,
                record,
                isHidden: hiddenKeys.has(key),
            }
        })
    return [...listed, ...custom]
}

export function visibleAssets(chain: ChainId, tokens: WalletTokens): AssetId[] {
    const visible = tokenEntries(chain, tokens).filter((entry) => !entry.isHidden)
    return [nativeAsset(chain), ...visible.map((entry) => entry.asset)]
}

export function isHiddenAsset(asset: AssetId, tokens: WalletTokens): boolean {
    const key = assetKey(asset)
    return asset.kind === "token" && tokens.hidden.some((token) => tokenKey(token) === key)
}

export function matchesToken(entry: TokenEntry, query: string): boolean {
    return [entry.name, entry.symbol, entry.contract].some((text) =>
        text.toLowerCase().includes(query),
    )
}

export function withTokenHidden(
    tokens: WalletTokens,
    token: Token,
    isHidden: boolean,
): WalletTokens {
    const key = tokenKey(token)
    const others = tokens.hidden.filter((entry) => tokenKey(entry) !== key)
    return { ...tokens, hidden: isHidden ? [...others, token] : others }
}
