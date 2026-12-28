import { queryOptions, useQuery } from "@tanstack/react-query"
import type { QueryClient } from "@tanstack/react-query"

import type { LockState, WalletRecord } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"

export const walletKeys = {
    root: ["wallets"] as const,
}

export const walletQueries = {
    all: () =>
        queryOptions({
            queryKey: walletKeys.root,
            queryFn: () => ipc.listWallets(),
        }),

    lockState: () =>
        queryOptions({
            queryKey: ["session", "lock"] as const,
            queryFn: () => ipc.getLockState(),
        }),

    importedAccounts: () =>
        queryOptions({
            queryKey: ["imported-accounts"] as const,
            queryFn: () => ipc.listImportedAccounts(),
        }),
}

export async function ensureLockState(client: QueryClient): Promise<LockState | null> {
    try {
        return await client.query({ ...walletQueries.lockState(), staleTime: "static" })
    } catch {
        return null
    }
}

export function patchWallet(
    client: QueryClient,
    walletId: number | null,
    update: (wallet: WalletRecord) => WalletRecord,
): void {
    client.setQueryData(walletQueries.all().queryKey, (rows) =>
        rows?.map((row) => (row.id === walletId ? update(row) : row)),
    )
}

type ActiveWallet =
    | { isUnlocked: false; wallet: null; walletId: null; walletName: null }
    | { isUnlocked: true; wallet: WalletRecord | null; walletId: number; walletName: string }

export function useActiveWallet(): ActiveWallet {
    const lock = useQuery(walletQueries.lockState())
    const unlocked = lock.data?.kind === "unlocked" ? lock.data : null
    const walletId = unlocked?.walletId ?? null
    const wallets = useQuery({
        ...walletQueries.all(),
        select: (rows: WalletRecord[]) => rows.find((row) => row.id === walletId) ?? null,
    })

    if (unlocked === null) {
        return { isUnlocked: false, wallet: null, walletId: null, walletName: null }
    }
    return {
        isUnlocked: true,
        wallet: wallets.data ?? null,
        walletId: unlocked.walletId,
        walletName: unlocked.walletName,
    }
}

export function useHasOwnMoneroSeed(): boolean {
    return useQuery(walletQueries.importedAccounts()).data?.includes("monero") === true
}
