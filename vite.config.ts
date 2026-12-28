import { defineConfig } from "vite-plus"

export default defineConfig({
    fmt: {
        semi: false,
        sortImports: {
            groups: [
                "builtin",
                "external",
                "internal",
                ["side_effect", "side_effect_style", "style"],
                "unknown",
            ],
        },
        sortTailwindcss: {
            stylesheet: "apps/wallet/src/styles/index.css",
            functions: ["appendClassName"],
        },
        overrides: [
            {
                files: ["apps/web/**"],
                options: { sortTailwindcss: { stylesheet: "apps/web/src/styles/index.css" } },
            },
        ],
        ignorePatterns: ["**/*.gen.ts", "**/*.gen.tsx", "**/*.toml", "**/tests/stored"],
    },
    lint: {
        plugins: ["eslint", "typescript", "react", "import", "unicorn", "oxc", "promise"],
        jsPlugins: ["eslint-plugin-better-tailwindcss", "vite-plus/oxlint-plugin"],
        options: {
            typeAware: true,
            typeCheck: true,
            denyWarnings: true,
            reportUnusedDisableDirectives: "deny",
        },
        env: { browser: true, es2024: true },
        categories: {
            correctness: "error",
            suspicious: "error",
            pedantic: "error",
            perf: "error",
            style: "error",
            restriction: "error",
            nursery: "error",
        },
        ignorePatterns: ["apps/wallet/src-tauri/gen", "**/*.gen.ts", "**/*.gen.tsx"],
        rules: {
            "better-tailwindcss/enforce-canonical-classes": "error",
            "better-tailwindcss/no-unnecessary-whitespace": "error",
            "eslint/func-style": ["error", "declaration"],
            "eslint/id-denylist": [
                "error",
                "val",
                "tmp",
                "res",
                "buf",
                "str",
                "ctx",
                "cfg",
                "conf",
                "req",
                "resp",
                "msg",
                "err",
                "conn",
                "addr",
                "sig",
                "prev",
                "len",
                "idx",
                "cb",
                "evt",
                "el",
                "btn",
                "out",
                "obj",
                "arr",
                "num",
                "opts",
                "meta",
                "dir",
                "dest",
                "src",
                "dst",
                "pos",
                "ret",
                "fn",
            ],
            "eslint/max-params": ["error", { max: 5 }],
            "eslint/no-duplicate-imports": ["error", { allowSeparateTypeImports: true }],
            "eslint/no-empty": ["error", { allowEmptyCatch: true }],
            "eslint/no-restricted-globals": [
                "error",
                {
                    checkGlobalObject: true,
                    globals: [
                        { name: "fetch", message: "The webview has no network access." },
                        { name: "XMLHttpRequest", message: "The webview has no network access." },
                        { name: "WebSocket", message: "The webview has no network access." },
                        { name: "EventSource", message: "The webview has no network access." },
                        { name: "Image", message: "The webview has no network access." },
                        { name: "open", message: "The webview opens no windows." },
                    ],
                },
            ],
            "eslint/no-restricted-imports": [
                "error",
                {
                    patterns: [
                        { regex: "^[.]" },
                        {
                            regex: "^@base-ui/react/(alert-dialog|collapsible|combobox|context-menu|dialog|drawer|menu|popover|preview-card|select|tooltip)$",
                            message: "Import this from ui/, which owns its enter and exit motion.",
                        },
                    ],
                },
            ],
            "eslint/no-restricted-properties": [
                "error",
                {
                    object: "navigator",
                    property: "sendBeacon",
                    message: "The webview has no network access.",
                },
            ],
            "eslint/no-use-before-define": ["error", { functions: false }],
            "eslint/no-void": ["error", { allowAsStatement: true }],
            "eslint/one-var": ["error", "never"],
            "eslint/sort-imports": ["error", { ignoreDeclarationSort: true }],
            "import/no-unassigned-import": ["error", { allow: ["**/*.css"] }],
            "react/forbid-dom-props": [
                "error",
                {
                    forbid: [
                        { propName: "title", message: "Use TooltipText from ui/tooltip.tsx." },
                    ],
                },
            ],
            "typescript/explicit-member-accessibility": ["error", { accessibility: "no-public" }],
            "typescript/only-throw-error": [
                "error",
                {
                    allow: [
                        { from: "package", package: "@tanstack/router-core", name: ["Redirect"] },
                    ],
                },
            ],
            "vite-plus/prefer-vite-plus-imports": "error",

            "eslint/complexity": "off",
            "eslint/default-case": "off",
            "eslint/id-length": "off",
            "eslint/init-declarations": "off",
            "eslint/max-lines": "off",
            "eslint/max-lines-per-function": "off",
            "eslint/max-statements": "off",
            "eslint/no-bitwise": "off",
            "eslint/no-magic-numbers": "off",
            "eslint/no-ternary": "off",
            "eslint/no-undefined": "off",
            "eslint/sort-keys": "off",
            "import/exports-last": "off",
            "import/group-exports": "off",
            "import/max-dependencies": "off",
            "import/no-named-export": "off",
            "import/prefer-default-export": "off",
            "oxc/no-async-await": "off",
            "oxc/no-optional-chaining": "off",
            "oxc/no-rest-spread-properties": "off",
            "react/forbid-component-props": "off",
            "react/jsx-filename-extension": "off",
            "react/jsx-max-depth": "off",
            "react/jsx-no-literals": "off",
            "react/jsx-props-no-spreading": "off",
            "react/no-multi-comp": "off",
            "react/only-export-components": "off",
            "react/react-in-jsx-scope": "off",
            "react/todo": "off",
            "typescript/consistent-return": "off",
            "typescript/explicit-function-return-type": "off",
            "typescript/explicit-module-boundary-types": "off",
            "typescript/prefer-readonly-parameter-types": "off",
            "typescript/promise-function-async": "off",
            "unicorn/no-null": "off",
            "unicorn/prefer-global-this": "off",
        },
        settings: {
            "better-tailwindcss": {
                cwd: "apps/wallet",
                entryPoint: "src/styles/index.css",
                selectors: [
                    {
                        kind: "attribute",
                        name: "^(?:className|.*ClassName)$",
                        match: [
                            { type: "strings" },
                            { type: "objectValues" },
                            { type: "anonymousFunctionReturn", match: [{ type: "strings" }] },
                        ],
                    },
                    { kind: "callee", name: "^appendClassName$", match: [{ type: "strings" }] },
                    {
                        kind: "callee",
                        name: "^(?:useRender|mergeProps)$",
                        match: [{ type: "objectValues", path: "^(?:props[.])?className$" }],
                    },
                    {
                        kind: "variable",
                        name: "^[A-Z][A-Z0-9_]*_CLASSES$",
                        match: [{ type: "strings" }, { type: "objectValues" }],
                    },
                ],
            },
        },
        overrides: [
            {
                files: [
                    "**/*.config.ts",
                    "apps/wallet/notices.ts",
                    "apps/web/src/prerender.tsx",
                    "packages/icons/generate.ts",
                ],
                env: { node: true },
                rules: {
                    "import/no-default-export": "off",
                    "import/no-nodejs-modules": "off",
                    "unicorn/import-style": "off",
                },
            },
            {
                files: ["apps/web/**"],
                rules: {
                    "better-tailwindcss/enforce-canonical-classes": [
                        "error",
                        { cwd: "apps/web", entryPoint: "src/styles/index.css" },
                    ],
                    "eslint/no-restricted-globals": "off",
                },
            },
            {
                files: ["apps/wallet/src/ui/**"],
                rules: {
                    "eslint/no-restricted-imports": [
                        "error",
                        {
                            patterns: [
                                { regex: "^[.]" },
                                {
                                    regex: "^@/((ipc|store|query|widgets|features|shell)/|(main|router|session|store)[.]tsx?$)",
                                    message:
                                        "ui/ holds primitives that know nothing about the app.",
                                },
                            ],
                        },
                    ],
                },
            },
        ],
    },
    run: {
        tasks: {
            check: { command: "vp check" },
            knip: { command: "knip" },
        },
    },
})
