import { queryOptions } from "@tanstack/react-query"

import type { AppSettings } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import type { IpcMutationOptions } from "@/query/mutation.ts"

export const settingKeys = {
    root: ["settings"] as const,
}

export const settingQueries = {
    all: () =>
        queryOptions({
            queryKey: settingKeys.root,
            queryFn: () => ipc.getSettings(),
        }),
}

interface SettingMutationOptions<TVariables> extends Omit<
    IpcMutationOptions<null, TVariables>,
    "invalidates" | "optimistic"
> {
    patch: (value: TVariables, settings: AppSettings) => Partial<AppSettings>
}

export function useSettingMutation<TVariables>({
    patch,
    ...options
}: SettingMutationOptions<TVariables>) {
    return useIpcMutation<null, TVariables>({
        ...options,
        invalidates: [settingKeys.root],
        optimistic: (client, value) => {
            client.setQueryData(settingQueries.all().queryKey, (current) =>
                current === undefined ? current : { ...current, ...patch(value, current) },
            )
        },
    })
}
