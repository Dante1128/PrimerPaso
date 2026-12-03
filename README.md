# PrimerPaso 🪙

> **Tu ahorro abre tu primer crédito.**

PrimerPaso es un MVP de plataforma de **créditos para estudiantes
universitarios en Bolivia respaldados por ahorro en USDC**, construido sobre
**Stellar** y **Soroban**. El estudiante (o un familiar garante) bloquea USDC
como garantía en un contrato inteligente y recibe un préstamo por el 80% del
monto bloqueado. Cada cuota pagada libera automáticamente una parte
proporcional de la garantía y construye su historial crediticio. Al terminar
de pagar, recupera todo su ahorro y obtiene una credencial de buen pagador
verificable on-chain.

> ⚠️ **Todo funciona en Stellar TESTNET, con dinero de prueba. No hay valor
> real ni dinero real involucrado.**

---

## Características

Para comprobar cambios, aplicar migraciones y recuperar el indexador, ver
[operación y pruebas](docs/operacion-y-pruebas.md). La configuración local
requiere Supabase; una conexión SQLite antigua no es suficiente.
Estado de cierre y pendientes externos: [checklist](docs/checklist.md).

- **Landing** con simulador exacto (misma matemática del contrato): garantía,
  comisión, lo que recibes, costo bruto y neto, y calendario de liberación.
- **Registro**: cuenta con código por email (Supabase Auth), rol, datos
  universitarios, KYC (SEP-12, documentos en un bucket privado), wallet
  Freighter con SEP-10 y fondeo de testnet.
- **Panel del estudiante**: simulador y solicitud, invitar garante, bloquear
  garantía y firmar el préstamo, pagar cuotas en USDC, garantía liberada,
  puntaje, credencial on-chain e historial con enlaces a stellar.expert.
- **Panel del garante**: vincularse con un código, bloquear la garantía, ver el
  avance y las liberaciones, y pagar por el estudiante.
- **Panel del operador**: revisión de KYC (con documentos) y de solicitudes.
- **Panel del admin**: pool e ingresos, mora y liquidación en vivo, parámetros
  del contrato (set_params) y las herramientas del operador.
- **Verificador público** `/verificar/<dirección>`: puntaje e historial leídos
  de la blockchain, sin datos personales.
- **Indexador** de eventos (Stellar RPC → Supabase) con cron protegido.

## Stack

| Capa | Tecnología |
|---|---|
| Contratos | Rust + `soroban-sdk` 28, desplegados con Stellar CLI en Testnet |
| Frontend | Next.js 16 (App Router) + TypeScript + Tailwind CSS v4 |
| Wallet | API oficial de Freighter (`@stellar/freighter-api`) |
| Backend | API routes de Next.js + Stellar JS SDK + Stellar RPC (sin Horizon) |
| Base de datos | Supabase (PostgreSQL con RLS) + Storage privado `kyc-docs` |
| Autenticación | Supabase Auth (`@supabase/ssr`, código por email) + SEP-10 para la wallet |

La interfaz está en **español** y usa un tema **claro** (sin modo oscuro).
**Ningún dato personal se guarda en la blockchain**: en la cadena solo viven
direcciones Stellar y montos; los datos personales están en la base de datos.

---

## Estructura

```
PrimerPaso/
├─ contracts/        Contratos Soroban (Rust)
│  ├─ contracts/loan/      Préstamo y garantía
│  └─ contracts/history/   Historial crediticio y credencial
├─ app/              Aplicación Next.js (frontend + API routes)
│  ├─ app/           Rutas (páginas y /api)
│  ├─ components/    Componentes de UI
│  └─ lib/           Lógica (auth, db, stellar, soroban, sep10, wallet)
├─ supabase/         Migraciones PostgreSQL y políticas RLS
└─ docs/             Documentación (direcciones desplegadas, etc.)
```

---

## Requisitos previos

- **Node.js** 20+ y npm.
- **Rust** + target `wasm32v1-none` (para compilar contratos):
  ```bash
  rustup target add wasm32v1-none
  ```
- **Stellar CLI** 28+ (`stellar --version`). En Windows: `winget install Stellar.StellarCLI`.
- Extensión de navegador **Freighter** (para firmar en el panel).

> En Windows, si `cargo` o `stellar` no están en el PATH tras instalarlos,
> antepón en PowerShell:
> `$env:Path = "$env:USERPROFILE\.cargo\bin;C:\Program Files (x86)\Stellar CLI;$env:Path"`

---

## Puesta en marcha

### 1) Contratos: compilar y probar

```bash
cd contracts
cargo test            # pruebas unitarias de ambos contratos
stellar contract build
```

### 2) Desplegar a Testnet (opcional)

Ya hay un despliegue vigente (ver [Direcciones](#direcciones-en-testnet)). Si
quieres desplegar el tuyo:

```bash
# Identidades fondeadas
stellar keys generate primerpaso-admin  --network testnet --fund
stellar keys generate primerpaso-issuer --network testnet --fund

# Token USDC de prueba (Stellar Asset Contract)
stellar contract asset deploy --asset USDC:<ISSUER_ADDR> --source primerpaso-issuer --network testnet

# Contratos
stellar contract deploy --wasm target/wasm32v1-none/release/loan.wasm    --source primerpaso-admin --network testnet
stellar contract deploy --wasm target/wasm32v1-none/release/history.wasm --source primerpaso-admin --network testnet

# Inicialización y cableado
stellar contract invoke --id <HISTORY> --source primerpaso-admin --network testnet -- initialize --admin <ADMIN> --loan_contract <LOAN>
stellar contract invoke --id <LOAN> --source primerpaso-admin --network testnet -- initialize --admin <ADMIN> --treasury <TREASURY> --history <HISTORY> --usdc <USDC> --params '<PARAMS_JSON>'
stellar contract invoke --id <LOAN> --source primerpaso-admin --network testnet -- set_operator --operator <OPERATOR> --enabled true

# Liquidez del pool (desde donde se desembolsan los préstamos)
stellar contract invoke --id <USDC> --source primerpaso-issuer --network testnet -- mint --to <TREASURY> --amount 1000000000000
stellar contract invoke --id <USDC> --source primerpaso-treasury --network testnet -- approve --from <TREASURY> --spender <LOAN> --amount 1000000000000 --live_until_ledger <LEDGER_FUTURO>
```

La treasury necesita trustline al USDC antes del mint. `PARAMS_JSON` es el objeto
`LoanParams` de `contracts/contracts/loan/src/lib.rs` (montos con 7 decimales
enteros). Usa los valores de [despliegue-testnet](docs/despliegue-testnet.md).
Luego copia las direcciones resultantes a `app/.env.local`.

### 3) Aplicación

```bash
cd app
npm install
cp .env.example .env.local    # y completa los valores (ver más abajo)
npm run db:seed               # usuarios y datos de prueba en Supabase
npm run dev                   # http://localhost:3000
```

Variables (todas documentadas en [`app/.env.example`](app/.env.example)):
- Supabase: `NEXT_PUBLIC_SUPABASE_URL`, `NEXT_PUBLIC_SUPABASE_PUBLISHABLE_KEY` y
  `SUPABASE_SECRET_KEY` (`sb_secret_…`, solo servidor).
- Contratos: `NEXT_PUBLIC_LOAN_CONTRACT_ID`, `NEXT_PUBLIC_HISTORY_CONTRACT_ID`,
  `NEXT_PUBLIC_USDC_CONTRACT_ID`, `TREASURY_ADDRESS`.
- Llaves de servidor: `ADMIN_SECRET_KEY`, `OPERATOR_SECRET_KEY`, `SEP10_SERVER_SECRET`,
  `CRON_SECRET` y, para el faucet de testnet, `USDC_ISSUER_SECRET`.

> Para que el email traiga un **código** de 6 dígitos (y no solo un enlace), en
> Supabase → Authentication → Email Templates agrega `{{ .Token }}` a las
> plantillas "Confirm signup" y "Magic Link".

---

## Direcciones en Testnet

| Qué | Dirección |
|---|---|
| Contrato **loan** | `CCTKZYY5P5BGBMEMARWD6C6GUUVHOXQDSFW55MV7SRZVLLDVHHIOSO65` |
| Contrato **history** | `CCZVHPN2ODQURHPNDFLDN5O5DHQTFGD4YMWQTPJWJ5FMSQ5JKPIFSQCM` |
| Token **USDC** de prueba | `CAPMNKFCRHNSIVOSQU3M65NEOYTYWT5VZJXQT5YAG3LYKKKMMZGKDX7J` |
| Treasury (pool, 100.000 USDC) | `GBZAS6OTJJ37L32HWX464CB6AAOPT2GYPLWIBAN3CJHTRQ5K3A2WNEI6` |

Detalles completos, parámetros y enlaces a stellar.expert en
[`docs/despliegue-testnet.md`](docs/despliegue-testnet.md).

## Cuentas de prueba (testnet)

Son **solo para testnet**: las crea `npm run db:seed` (que se niega a correr en
mainnet) y nunca deben existir en la base de producción.

**Cómo ingresar:** en `/ingresar`, pestaña **"Con contraseña"**, con el email de
la tabla y la contraseña **`PrimerPaso2026!`** (o la de `SEED_PASSWORD` si está
definida).

| Cuenta | Rol | Situación |
|---|---|---|
| `admin@primerpaso.test` | Administrador | Pool e ingresos, mora y liquidación, parámetros, KYC, solicitudes, equipo y auditoría. |
| `operador@primerpaso.test` | Operador | Revisa KYC y solicitudes. |
| `carlos@primerpaso.test` | Estudiante | UPB, KYC aprobado, wallet de demo; préstamo #1 liquidado. |
| `maria@primerpaso.test` | Estudiante | UMSA, KYC aprobado, Rosa es su garante; préstamos #2 y #4 liquidados. |
| `rosa@primerpaso.test` | Garante | Garante de María, KYC aprobado, wallet con USDC de prueba. |
| `lucia@primerpaso.test` | Estudiante | UCB, KYC aprobado; préstamo #3 pagado completo (tiene su credencial). |
| `ana@primerpaso.test` | Estudiante | UMSS, KYC aprobado, wallet con USDC de prueba; préstamo #5 activo. |

La situación cambia con cada demo; `npm run db:seed` imprime al final el estado
real de las 7 cuentas.

- En testnet el **MFA del staff está desactivado** (`REQUIRE_STAFF_MFA=false`):
  admin y operador entran solo con contraseña, y el panel muestra el aviso
  "MFA desactivado (solo testnet)" con la opción de activarlo.
- El staff no puede entrar con Google; el rol de un estudiante o garante no se
  cambia después del registro.
- Qué cambia en producción (MFA, CAPTCHA, llaves multifirma, admin creado a
  mano): [`docs/seguridad.md`](docs/seguridad.md).

---

## Contratos Soroban

PrimerPaso es el único prestamista: presta desde su **treasury** (pool) y todo
se maneja en **USDC** on-chain.

### `loan` — garantía y préstamo
- `initialize(admin, treasury, history, usdc, params)` — el único activo es USDC.
- Admin: `set_params`, `set_operator(addr, bool)`, `set_treasury`, `pause` /
  `unpause`, `upgrade(wasm_hash)`.
- `deposit_collateral(depositor, borrower, amount) -> position_id` y
  `withdraw_unused(depositor, position_id)` (solo si el préstamo no se abrió).
- `open_loan(operator, position_id, principal, installments, first_due_ts, period_seconds) -> loan_id`
  — firman el operator y el prestatario; valida LTV (80%), monto (100–3.000) y
  cuotas (≤ 12). La treasury desembolsa `capital - comisión` (1%) mediante la
  *allowance* que otorga al contrato (`approve`); la comisión queda en la treasury.
- `repay(payer, loan_id, principal, interest)` — interés primero; todo va a la
  treasury; el capital libera garantía proporcional al depositante
  (`capital_pagado * garantía_inicial / capital_inicial`, el último pago libera todo).
- `liquidate(caller, loan_id)` — admin u operator, tras vencimiento + gracia:
  capital + interés + recargo (2% sobre lo vencido) a la treasury; el remanente
  vuelve al **depositante** (puede ser el garante).
- Lecturas: `get_loan`, `get_position`, `get_params`, `quote_release`,
  `quote_next_payment`, `is_overdue`, `pool_available`, `is_operator`.
- Interés simple sobre saldo: `saldo * rate_bps / 10000 / 12` por periodo (8% anual).

Ejemplo de referencia: garantía 1.250, préstamo 1.000 en 10 cuotas de 100 →
recibe 990 (comisión 10), interés total 36,67 y cada pago libera 125.

### `history` — historial crediticio
- `initialize(admin, loan_contract)`; `record_payment` y `record_default` solo los llama `loan`.
- Credencial de buen pagador **no transferible**, emitida automáticamente al saldar.
- `get_score` (300–850), `get_record`, `get_credential`, `verify`.

**Pruebas:** pruebas unitarias (`cargo test`), incluido el ejemplo de
referencia exacto, límites, comisión, liquidación antes/después de la gracia,
remanente al garante y pausa global.

---

## Limitaciones conocidas (MVP)

- Todo corre en **Stellar Testnet** con USDC de prueba emitido por PrimerPaso.
- Demo con **cuotas de 5 minutos** (`LOAN_PERIOD_SECONDS=300`) y **gracia de
  120 s**, para mostrar vencimientos y liquidación en vivo. En producción: 30 días.
- El email de Supabase gratuito tiene un **límite de envíos por hora**; para
  uso real conviene un SMTP propio.
- El cron del indexador hay que **programarlo** al desplegar; mientras tanto la
  caché se actualiza tras cada transacción hecha desde la app (y con
  `npm run indexar` o el botón "Sincronizar" del admin).
- La **allowance** de la treasury al contrato vence (~170 días) y hay que
  renovarla (ver `docs/despliegue-testnet.md`).
- Fase 2 pendiente: rendimiento de la garantía (Blend / DeFindex, 75/25); ver
  [diseño y criterios de aceptación](docs/fase-2-rendimiento-garantia.md).

---

## Licencia

Proyecto educativo. Sin garantía. Uso exclusivo en Testnet.
