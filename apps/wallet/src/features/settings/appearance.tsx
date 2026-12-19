import { useSuspenseQuery } from "@tanstack/react-query"

import type { BackdropSetting } from "@/ipc/bindings.gen.ts"
import { ipc } from "@/ipc/client.ts"
import { appQueries } from "@/query/app.ts"
import { useIpcMutation } from "@/query/mutation.ts"
import { patchSettings, settingKeys, settingQueries } from "@/query/setting.ts"
import { Field } from "@/ui/field.tsx"
import { SectionHeader } from "@/ui/section-header.tsx"
import { Switch } from "@/ui/switch.tsx"

export function AppearanceView() {
    const settings = useSuspenseQuery(settingQueries.all())
    const windowBackdrop = useSuspenseQuery(appQueries.windowBackdrop())

    const saveBackdrop = useIpcMutation<null, BackdropSetting>({
        mutationFn: ipc.setBackdrop,
        invalidates: [settingKeys.root],
        optimistic: (client, backdrop) => {
            patchSettings(client, { backdrop })
        },
        errorTitle: "Could not change the window background",
    })

    const saveReducedMotion = useIpcMutation<null, boolean>({
        mutationFn: ipc.setReducedMotionEnabled,
        invalidates: [settingKeys.root],
        optimistic: (client, isEnabled) => {
            patchSettings(client, { isReducedMotionEnabled: isEnabled })
        },
        errorTitle: "Could not change the motion setting",
    })

    return (
        <>
            <SectionHeader
                level="page"
                title="Appearance"
                description="Choose how the window looks and moves."
            />

            <div className="space-y-3">
                {windowBackdrop.data === "composed" ? (
                    <Field
                        label="Window background"
                        hint="Shows a blur of whatever is behind the window."
                    >
                        <label className="flex items-center gap-2 text-body">
                            <Switch
                                checked={settings.data.backdrop === "blur"}
                                onCheckedChange={(isBlurred) => {
                                    saveBackdrop.mutate(isBlurred ? "blur" : "solid")
                                }}
                            />
                            Blur behind the window
                        </label>
                    </Field>
                ) : (
                    <p className="text-fg-muted">Window blur is not available on this device.</p>
                )}

                <Field
                    label="Motion"
                    hint="Replaces sliding, zooming, and animated charts with fades or instant changes. Jelly uses this setting instead of your system's."
                >
                    <label className="flex items-center gap-2 text-body">
                        <Switch
                            checked={settings.data.isReducedMotionEnabled}
                            onCheckedChange={(isEnabled) => {
                                saveReducedMotion.mutate(isEnabled)
                            }}
                        />
                        Reduce motion
                    </label>
                </Field>
            </div>
        </>
    )
}
