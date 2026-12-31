import type { AssetId, ChainId, Token, TokenRecord, WalletTokens } from "@/ipc/bindings.gen.ts"
import {
    assetKey,
    assetName,
    assetSymbol,
    nativeAsset,
    shippedTokens,
    tokenKey,
} from "@/lib/chain.ts"

export interface TokenEntry {
    key: string
    asset: AssetId
    token: Token
    contract: string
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
            contract,
            name: record?.name ?? assetName(asset),
            symbol: record?.symbol ?? assetSymbol(asset),
            record,
            isHidden: hiddenKeys.has(key),
        }
    }

    const listed = shippedTokens(chain).map(({ token, contract }) => entry(token, contract, null))
    const custom = tokens.custom
        .filter(({ token }) => token.chain === chain)
        .map((record) => entry(record.token, record.token.contract, record))
    return [...listed, ...custom]
}

export function visibleAssets(chain: ChainId, tokens: WalletTokens): AssetId[] {
    const hiddenKeys = new Set(tokens.hidden.map((token) => tokenKey(token)))
    const custom = tokens.custom.filter(({ token }) => token.chain === chain)
    const visible = [...shippedTokens(chain), ...custom]
        .filter(({ token }) => !hiddenKeys.has(tokenKey(token)))
        .map(({ token }): AssetId => ({ kind: "token", value: token }))
    return [nativeAsset(chain), ...visible]
}

export function isHiddenAsset(asset: AssetId, tokens: WalletTokens): boolean {
    const key = assetKey(asset)
    return tokens.hidden.some((token) => tokenKey(token) === key)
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
