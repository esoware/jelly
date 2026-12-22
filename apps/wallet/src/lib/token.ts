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

    function entry(token: Token, contract: string, record: TokenRecord | null): TokenEntry {
        const asset: AssetId = { kind: "token", value: token }
        const key = tokenKey(token)
        return {
            key,
            asset,
            token,
            chain,
            contract,
            decimals: assetDecimals(asset),
            name: record?.name ?? assetName(asset),
            symbol: record?.symbol ?? assetSymbol(asset),
            record,
            isHidden: hiddenKeys.has(key),
        }
    }

    const listed = shippedAssets(chain).flatMap((asset) => {
        const contract = assetContract(asset)
        return asset.kind === "token" && contract !== null
            ? [entry(asset.value, contract, null)]
            : []
    })
    const custom = tokens.custom
        .filter(({ token }) => token.chain === chain)
        .map((record) => entry(record.token, record.token.contract, record))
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
