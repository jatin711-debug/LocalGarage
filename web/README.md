# LocalGarage web library

This directory contains the Preact/TypeScript application used by the v0.7
daemon. It is deliberately self-contained: no CDN assets, remote fonts, or
external identity provider are required.

```powershell
bun install
bun run typecheck
bun run dev
```

The development server proxies `/v1/*` to `LG_DAEMON_URL` (default
`http://127.0.0.1:7700`) and serves the embedded-style `/app` routes locally.
For a production bundle, run `bun run build`; the generated `app.js` and
`app.css` are embedded into `lgd` at compile time.

The application uses authenticated account cookies, echoes the login CSRF token
on browser mutations, and uploads through the same bounded 4 MiB resumable
session protocol as other clients.

The dark dashboard includes Photos, Videos, and file-library views plus an
administrator account panel. Admins can create member accounts with an
optional logical plaintext quota; the response contains a generated one-time
password that must be handed to the user securely. The first login renders a
mandatory password-change screen, and the user cannot access library routes
until it succeeds. Quotas can be edited or cleared from the same panel.

The UI uses small local Preact primitives in `src/components/ui.tsx` with
shadcn-inspired variants. Bun remains both the development proxy and bundler:
the result is embedded into the Rust daemon, so PC development is convenient
without adding Vite or a runtime dependency to Termux/production.
