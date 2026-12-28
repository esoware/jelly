import type {
    AddressRecord,
    Amount,
    AssetId,
    AssetMeta,
    ChainId,
    ChainMeta,
    Coin,
    CoinMeta,
    CustomToken,
    KeySource,
    ScriptKind,
    Token,
    TokenRecord,
} from "@/ipc/bindings.gen.ts"
import { formatAmount } from "@/lib/amount.ts"
import { truncateMiddle } from "@/lib/format.ts"
import { createSignal } from "@/lib/signal.ts"

let chainsById: ReadonlyMap<ChainId, ChainMeta> = new Map()

let coinsById: ReadonlyMap<Coin, CoinMeta> = new Map()

let assetsByKey: ReadonlyMap<string, AssetMeta> = new Map()

export const customTokens = createSignal<ReadonlyMap<string, TokenRecord>>(new Map())

export function tokenKey(token: Token): string {
    return typeof token === "string"
        ? `token:${token}`
        : `custom:${token.chain}:${String(token.decimals)}:${token.contract}`
}

export function assetKey(asset: AssetId): string {
    return asset.kind === "native" ? `native:${asset.value}` : tokenKey(asset.value)
}

export function isSameAsset(a: AssetId, b: AssetId): boolean {
    return assetKey(a) === assetKey(b)
}

export function installCustomTokens(records: readonly TokenRecord[]): void {
    customTokens.set(new Map(records.map((record) => [tokenKey(record.token), record])))
}

export function customToken(asset: AssetId): CustomToken | null {
    return asset.kind === "token" && typeof asset.value !== "string" ? asset.value : null
}

export function customRecord(asset: AssetId): TokenRecord | null {
    return customTokens.get().get(assetKey(asset)) ?? null
}

export function installCatalog(
    chains: readonly ChainMeta[],
    coins: readonly CoinMeta[],
    assets: readonly AssetMeta[],
): void {
    chainsById = new Map(chains.map((entry) => [entry.chain, entry]))
    coinsById = new Map(coins.map((entry) => [entry.coin, entry]))
    assetsByKey = new Map(assets.map((entry) => [assetKey(entry.asset), entry]))
}

export function allChains(): readonly ChainId[] {
    return [...chainsById.keys()]
}

export function chainMeta(chain: ChainId): ChainMeta {
    const entry = chainsById.get(chain)
    if (entry === undefined) {
        throw new Error(`The catalog has no chain ${chain}`)
    }
    return entry
}

function assetMeta(asset: AssetId): AssetMeta {
    const entry = assetsByKey.get(assetKey(asset))
    if (entry === undefined) {
        throw new Error(`The catalog has no asset ${assetKey(asset)}`)
    }
    return entry
}

export function coinMeta(coin: Coin): CoinMeta {
    const entry = coinsById.get(coin)
    if (entry === undefined) {
        throw new Error(`The catalog has no coin ${coin}`)
    }
    return entry
}

export function assetCoin(asset: AssetId): Coin {
    return assetMeta(asset).coin
}

export function assetFromKey(key: string): AssetId | null {
    const record = customTokens.get().get(key)
    return record === undefined
        ? (assetsByKey.get(key)?.asset ?? null)
        : { kind: "token", value: record.token }
}

export function isChainId(value: string): value is ChainId {
    return allChains().some((chain) => chain === value)
}

export function chainName(chain: ChainId): string {
    return chainMeta(chain).name
}

export function hasScriptChoice(chain: ChainId): boolean {
    return chainMeta(chain).scriptKinds.length > 1
}

export function examplePath(chain: ChainId): string {
    return chainMeta(chain).defaultPath.replace("{index}", "0")
}

const MAX_EXPLORER_TXID_CHARS = 128

export function explorerTxUrl(chain: ChainId, txid: string): string | null {
    if (txid.length === 0 || txid.length > MAX_EXPLORER_TXID_CHARS || /[^A-Za-z0-9]/u.test(txid)) {
        return null
    }
    return explorerUrl(chainMeta(chain).explorerTxUrl, "{txid}", txid)
}

export function explorerAddressUrl(chain: ChainId, address: string): string | null {
    return explorerUrl(chainMeta(chain).explorerAddressUrl, "{address}", address)
}

function explorerUrl(template: string | null, placeholder: string, value: string): string | null {
    if (template === null) {
        return null
    }
    return template.replace(placeholder, encodeURIComponent(value).replaceAll("%3A", ":"))
}

export function nativeAsset(chain: ChainId): AssetId {
    return { kind: "native", value: chain }
}

export function assetDecimals(asset: AssetId): number {
    return customToken(asset)?.decimals ?? assetMeta(asset).decimals
}

const CONTRACT_HEAD_CHARS = 6
const CONTRACT_TAIL_CHARS = 4

function shortContract(token: CustomToken): string {
    return truncateMiddle(token.contract, CONTRACT_HEAD_CHARS, CONTRACT_TAIL_CHARS)
}

export function assetSymbol(asset: AssetId): string {
    const token = customToken(asset)
    return token === null
        ? coinMeta(assetCoin(asset)).symbol
        : (customRecord(asset)?.symbol ?? shortContract(token))
}

export function assetName(asset: AssetId): string {
    const token = customToken(asset)
    return token === null
        ? coinMeta(assetCoin(asset)).name
        : (customRecord(asset)?.name ?? shortContract(token))
}

export function assetChain(asset: AssetId): ChainId {
    return customToken(asset)?.chain ?? assetMeta(asset).chain
}

export function canAssetCarryData(asset: AssetId): boolean {
    return asset.kind === "native" && chainMeta(asset.value).canCarryData
}

export function assetContract(asset: AssetId): string | null {
    return customToken(asset)?.contract ?? assetMeta(asset).contract
}

export function shownAsset(
    chain: ChainId,
    shownTokens: readonly Token[],
    assets: readonly AssetId[],
): AssetId {
    const shownKeys = new Set(shownTokens.map((token) => tokenKey(token)))
    return assets.find((asset) => shownKeys.has(assetKey(asset))) ?? nativeAsset(chain)
}

export function withShownAsset(shownTokens: readonly Token[], asset: AssetId): Token[] {
    const chain = assetChain(asset)
    const others = shownTokens.filter(
        (token) => assetChain({ kind: "token", value: token }) !== chain,
    )
    return asset.kind === "token" ? [...others, asset.value] : others
}

export function assetLabel(asset: AssetId): string {
    return `${assetSymbol(asset)} on ${chainName(assetChain(asset))}`
}

export function formatAssetAmount(amount: Amount, asset: AssetId): string {
    return `${formatAmount(amount, assetDecimals(asset))} ${assetLabel(asset)}`
}

export function shippedAssets(chain: ChainId): AssetId[] {
    return [...assetsByKey.values()]
        .filter((entry) => entry.chain === chain)
        .map((entry) => entry.asset)
}

interface AssetGroup {
    label: string | undefined
    assets: readonly AssetId[]
}

function isRealWorldAsset(asset: AssetId): boolean {
    return coinMeta(assetCoin(asset)).isRealWorldAsset
}

export function groupAssets(assets: readonly AssetId[]): AssetGroup[] {
    const listed = assets.filter((asset) => asset.kind === "token" && customToken(asset) === null)
    const groups: AssetGroup[] = [
        { label: undefined, assets: assets.filter((asset) => asset.kind === "native") },
        { label: "Tokens", assets: listed.filter((asset) => !isRealWorldAsset(asset)) },
        { label: "Real world assets", assets: listed.filter((asset) => isRealWorldAsset(asset)) },
        { label: "Added by you", assets: assets.filter((asset) => customToken(asset) !== null) },
    ]
    return groups.filter((group) => group.assets.length > 0)
}

export const SCRIPT_LABELS: Record<ScriptKind, string> = {
    p2tr: "Taproot",
    p2wpkh: "Native SegWit",
    p2sh_p2wpkh: "Wrapped SegWit",
    p2pkh: "Legacy",
    ton_v5r1: "V5R1",
    ton_v4r2: "V4R2",
    ton_telegram: "Telegram",
    ton_v3r2: "V3R2",
    ton_v3r1: "V3R1",
}

export const MONERO_SEED_NOTE =
    "The seed phrase does not restore your Monero account. Back up its own seed too."

export function describeKeySource(source: KeySource): string {
    switch (source.kind) {
        case "derived": {
            return source.path
        }
        case "imported": {
            return "Standalone key"
        }
        case "subaddress": {
            return `Subaddress ${String(source.major)}/${String(source.minor)}`
        }
    }
}

const SCRIPT_PURPOSES: Partial<Record<ScriptKind, string>> = {
    p2tr: "86'",
    p2wpkh: "84'",
    p2sh_p2wpkh: "49'",
    p2pkh: "44'",
}

const PATH_PURPOSE = /^m\/\d+'/u

function numberedPath(row: AddressRecord): string {
    const path = chainMeta(row.chain).defaultPath.replace("{index}", String(row.derivationIndex))
    const purpose = row.scriptKind === null ? undefined : SCRIPT_PURPOSES[row.scriptKind]
    return purpose === undefined ? path : path.replace(PATH_PURPOSE, `m/${purpose}`)
}

export function unlabeledName(row: AddressRecord): string {
    if (row.source.kind !== "derived" || row.source.path !== numberedPath(row)) {
        return describeKeySource(row.source)
    }
    const type =
        row.scriptKind === null || !hasScriptChoice(row.chain)
            ? "Address"
            : SCRIPT_LABELS[row.scriptKind]
    return `${type} #${String(row.derivationIndex)}`
}

export function isStandaloneKey(source: KeySource): boolean {
    return source.kind === "imported"
}

export function accountMembers(
    rows: readonly AddressRecord[],
    row: AddressRecord,
): readonly AddressRecord[] {
    const { source } = row
    if (source.kind !== "subaddress") {
        return [row]
    }
    return rows.filter(
        ({ source: other }) => other.kind === "subaddress" && other.major === source.major,
    )
}

export function keyHolders(
    rows: readonly AddressRecord[],
    row: AddressRecord,
): readonly AddressRecord[] {
    const { source } = row
    if (source.kind !== "imported") {
        return [row]
    }
    return rows.filter(
        (other) =>
            other.source.kind === "imported" && other.source.vaultEntry === source.vaultEntry,
    )
}
