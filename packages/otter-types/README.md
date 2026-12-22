# otter-types

TypeScript definitions for [Otter](https://github.com/octofhir/otter) runtime.

## Installation

```bash
npm install otter-types
```

This package depends on `@types/node` for Web API and Node.js type definitions.

## Usage

Add `"otter-types"` to `compilerOptions.types` to load the declarations in
your project. Keep any existing entries. A minimal `tsconfig.json` follows.

```json
{
  "compilerOptions": {
    "target": "ES2022",
    "module": "ESNext",
    "moduleResolution": "bundler",
    "lib": ["ES2022"],
    "types": ["otter-types"],
    "skipLibCheck": true
  }
}
```

## What's included

- **globals.d.ts** - CommonJS support (`require`, `module`, `exports`, `__dirname`, `__filename`)
- **sql.d.ts** - SQL and KV store APIs
- **serve.d.ts** - HTTP server APIs (`Otter.serve()`)
- **ffi.d.ts** - Native library and callback bindings for `otter:ffi`
- **xml.d.ts** - XML parsing and result types for `Otter.XML`

Web APIs (fetch, URL, TextEncoder, etc.) and Node.js APIs (fs, path, etc.) come from `@types/node`.

Core scheduling globals such as `queueMicrotask` are available without enabling
Web or Node APIs on a runtime. Their TypeScript signatures are also supplied by
`@types/node`; the type dependency does not determine which runtime extensions
are installed.
