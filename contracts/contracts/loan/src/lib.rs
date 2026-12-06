#![no_std]
//! Contrato de **Préstamo y Garantía** de PrimerPaso.
//!
//! PrimerPaso es el único prestamista. Todo se maneja en **USDC** y on-chain.
//!
//! Flujo (montos en la unidad mínima de USDC, 7 decimales):
//!
//! 1. Un **depositante** (el estudiante o su garante) bloquea garantía en
//!    USDC con [`LoanContract::deposit_collateral`] y obtiene una *posición*.
//! 2. Un **operator** y el **prestatario** firman [`LoanContract::open_loan`].
//!    El capital respeta el LTV y los límites de [`LoanParams`]. La
//!    **treasury** (pool) desembolsa `capital - comisión`; la comisión de
//!    originación se queda en la treasury. El desembolso usa una
//!    *allowance* que la treasury otorga a este contrato (`approve`).
//! 3. Interés simple sobre saldo, cobrado al inicio de cada periodo:
//!    `interés del periodo = saldo * rate_bps / 10000 / 12`.
//!    El interés pendiente se paga antes que el capital.
//! 4. Cada [`LoanContract::repay`] envía el USDC a la treasury y libera
//!    garantía al depositante en proporción al **capital** pagado:
//!    `liberada = capital_pagado * garantía_inicial / capital_inicial`; el
//!    último pago libera todo el remanente.
//! 5. Vencida una cuota y pasada la gracia, el admin o un operator puede
//!    [`LoanContract::liquidate`]: la treasury recibe capital pendiente +
//!    interés devengado + recargo, y el remanente vuelve al depositante.
//!
//! Invariante: `garantía bloqueada >= deuda / LTV`.
//! Sin datos personales en la cadena: solo direcciones y montos.

use soroban_sdk::{
    auth::{ContractContext, InvokerContractAuthEntry, SubContractInvocation},
    contract, contractclient, contracterror, contractevent, contractimpl, contracttype,
    panic_with_error, token, Address, BytesN, ContractExecutable, Env, Map, Symbol, TryFromVal,
    Val, Vec,
};
use soroban_sdk::{vec, IntoVal};

const BPS: i128 = 10_000;
const MESES_POR_ANIO: i128 = 12;

const DIA_EN_LEDGERS: u32 = 17_280;
const TTL_EXTENDER_A: u32 = 30 * DIA_EN_LEDGERS;
const TTL_UMBRAL: u32 = TTL_EXTENDER_A - DIA_EN_LEDGERS;
/// Tiempo aproximado de cierre de un ledger.
const SEGUNDOS_POR_LEDGER: u64 = 5;

#[contractclient(name = "HistoryClient")]
pub trait HistoryInterface {
    fn record_payment(env: Env, borrower: Address, loan_id: u64, on_time: bool, settled: bool);
    fn record_default(env: Env, borrower: Address, loan_id: u64);
}

/// Parámetros globales de la plataforma (porcentajes en bps). Editables por
/// el admin; cada préstamo congela los suyos al abrirse.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoanParams {
    /// Préstamo máximo respecto de la garantía (8000 = 80%).
    pub max_ltv_bps: u32,
    /// Tasa anual de interés simple sobre saldo (800 = 8%).
    pub rate_bps: u32,
    /// Comisión de originación, descontada del desembolso (100 = 1%).
    pub origination_fee_bps: u32,
    /// Recargo sobre lo vencido, cobrado en la liquidación (200 = 2%).
    pub late_fee_bps: u32,
    /// Fase 2: parte del rendimiento de la garantía para la plataforma.
    pub yield_share_platform_bps: u32,
    /// Gracia tras el vencimiento antes de poder liquidar, en segundos.
    pub grace_seconds: u64,
    /// Capital mínimo y máximo, en unidades mínimas de USDC.
    pub min_principal: i128,
    pub max_principal: i128,
    pub max_installments: u32,
}

#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PositionStatus {
    /// Garantía depositada, sin préstamo.
    Open,
    /// Garantía respaldando un préstamo.
    InUse,
    /// Garantía devuelta o tomada por completo.
    Closed,
}

/// Garantía bloqueada por un depositante a favor de un prestatario.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Position {
    pub id: u64,
    pub depositor: Address,
    pub borrower: Address,
    /// Monto depositado originalmente.
    pub amount: i128,
    /// Monto que sigue bloqueado en el contrato.
    pub locked: i128,
    pub loan_id: Option<u64>,
    pub status: PositionStatus,
}

/// Estado de rendimiento de una posición, separado para no cambiar la
/// codificación de las posiciones creadas por versiones anteriores.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct YieldPositionState {
    /// USDC líquido reservado para cubrir la deuda máxima de liquidación.
    pub reserve: i128,
    /// Participaciones de bóveda que siguen respaldando esta posición.
    pub invested_shares: i128,
    /// Base nominal en USDC de las participaciones todavía invertidas.
    pub invested_basis: i128,
    /// Participaciones separadas en reclamos pendientes del depositante.
    pub pending_shares: i128,
    /// Base nominal agregada de los reclamos pendientes.
    pub pending_basis: i128,
    /// Identificadores de reclamos que deben conservar su TTL.
    pub claim_ids: Vec<u64>,
    /// Rendimiento positivo ya rescatado, antes de repartirlo.
    pub yield_accrued: i128,
    /// Parte del rendimiento realizado asignada al depositante.
    pub yield_to_depositor: i128,
    /// Porcentaje de plataforma fijado al abrir el préstamo.
    pub platform_share_bps: u32,
}

/// Reclamo de participaciones DeFindex pendiente de rescate por el depositante.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct YieldClaim {
    pub id: u64,
    pub position_id: u64,
    pub loan_id: u64,
    pub depositor: Address,
    pub shares: i128,
    pub basis: i128,
    pub platform_share_bps: u32,
}

#[contracttype]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoanStatus {
    Active,
    Repaid,
    Liquidated,
}

/// Parámetros congelados al abrir el préstamo.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoanTerms {
    pub max_ltv_bps: u32,
    pub rate_bps: u32,
    pub origination_fee_bps: u32,
    pub late_fee_bps: u32,
    pub grace_seconds: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Loan {
    pub id: u64,
    pub position_id: u64,
    pub borrower: Address,
    pub depositor: Address,
    /// Capital inicial (lo que se adeuda).
    pub principal: i128,
    /// Comisión de originación retenida en la treasury.
    pub origination_fee: i128,
    /// Lo que efectivamente recibió el prestatario.
    pub disbursed: i128,
    pub principal_paid: i128,
    /// Interés devengado acumulado (incluye el ya pagado).
    pub interest_accrued: i128,
    pub interest_paid: i128,
    pub collateral_initial: i128,
    pub collateral_released: i128,
    pub installments: u32,
    pub installments_paid: u32,
    /// Vencimiento de la primera cuota; la cuota k vence en
    /// `first_due_ts + (k - 1) * period_seconds`.
    pub first_due_ts: u64,
    pub period_seconds: u64,
    /// Periodos cuyo interés ya se devengó.
    pub periods_accrued: u32,
    pub opened_at: u64,
    pub terms: LoanTerms,
    pub status: LoanStatus,
}

/// Lo que se debe hoy, para mostrar en la UI.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PaymentQuote {
    /// Interés devengado aún impago.
    pub interest_due: i128,
    pub principal_outstanding: i128,
    /// Capital que falta para completar la próxima cuota.
    pub next_installment_principal: i128,
    pub next_due_ts: u64,
    /// Capital de cuotas ya vencidas e impagas + interés pendiente.
    pub overdue_amount: i128,
    pub overdue: bool,
    /// Vencida y pasada la gracia: se puede liquidar.
    pub liquidatable: bool,
    /// Recargo que se cobraría en una liquidación hoy.
    pub late_fee: i128,
}

#[contracttype]
#[derive(Clone)]
pub enum DataKey {
    Admin,
    Treasury,
    History,
    Usdc,
    Params,
    Paused,
    NextPositionId,
    NextLoanId,
    Operator(Address),
    Position(u64),
    Loan(u64),
    YieldVault,
    YieldPosition(u64),
    NextYieldClaimId,
    YieldClaim(u64),
}

#[contracterror]
#[derive(Clone, Copy, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum Error {
    YaInicializado = 1,
    NoInicializado = 2,
    /// El contrato está en pausa.
    Pausado = 3,
    /// Quien firma no tiene permiso para esta operación.
    NoAutorizado = 4,
    PosicionNoExiste = 5,
    PrestamoNoExiste = 6,
    EstadoInvalido = 7,
    /// El capital supera el LTV máximo.
    ExcedeLtv = 8,
    /// Capital o número de cuotas fuera de los límites.
    FueraDeLimites = 9,
    ParametrosInvalidos = 10,
    MontoInvalido = 11,
    /// El pago supera lo adeudado.
    ExcedeDeuda = 12,
    /// Hay interés pendiente: debe pagarse antes que el capital.
    InteresPendiente = 13,
    /// La cuota no está vencida o la gracia no terminó.
    SinMora = 14,
    /// La treasury no tiene saldo o allowance suficiente.
    PoolInsuficiente = 15,
    InvarianteViolado = 16,
    /// La bóveda debe aceptar exactamente un activo igual al USDC del préstamo.
    BovedaIncompatible = 17,
    /// La configuración de bóveda es inmutable una vez asignada.
    BovedaYaConfigurada = 18,
    /// El retiro pendiente no existe o no pertenece al depositante.
    ReclamoNoExiste = 19,
    /// El rescate no devolvió un saldo positivo en el activo configurado.
    RescateNoDisponible = 20,
    /// La reserva líquida no alcanza la deuda máxima conservadora.
    ReservaInsuficiente = 21,
    /// Las participaciones invertidas no cubren el monto a separar.
    ParticipacionInsuficiente = 22,
}

// --- Eventos ---

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollateralDeposited {
    #[topic]
    pub position_id: u64,
    #[topic]
    pub borrower: Address,
    pub depositor: Address,
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoanOpened {
    #[topic]
    pub loan_id: u64,
    #[topic]
    pub borrower: Address,
    pub position_id: u64,
    pub depositor: Address,
    pub principal: i128,
    pub origination_fee: i128,
    pub disbursed: i128,
    pub collateral: i128,
    pub installments: u32,
    pub first_due_ts: u64,
    pub period_seconds: u64,
    pub rate_bps: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PaymentRecorded {
    #[topic]
    pub loan_id: u64,
    #[topic]
    pub borrower: Address,
    pub payer: Address,
    pub principal: i128,
    pub interest: i128,
    pub on_time: bool,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollateralReleased {
    #[topic]
    pub loan_id: u64,
    #[topic]
    pub depositor: Address,
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoanRepaid {
    #[topic]
    pub loan_id: u64,
    #[topic]
    pub borrower: Address,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoanLiquidated {
    #[topic]
    pub loan_id: u64,
    #[topic]
    pub borrower: Address,
    pub principal_due: i128,
    pub interest_due: i128,
    pub late_fee: i128,
    /// Lo que efectivamente se tomó de la garantía para la treasury.
    pub taken: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollateralReturned {
    #[topic]
    pub position_id: u64,
    #[topic]
    pub depositor: Address,
    pub amount: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct YieldVaultConfigured {
    #[topic]
    pub vault: Address,
    pub asset: Address,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct YieldPositionFunded {
    #[topic]
    pub position_id: u64,
    #[topic]
    pub loan_id: u64,
    pub liquid_reserve: i128,
    pub invested_basis: i128,
    pub shares: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct YieldClaimPending {
    #[topic]
    pub claim_id: u64,
    #[topic]
    pub position_id: u64,
    pub loan_id: u64,
    pub depositor: Address,
    pub basis: i128,
    pub shares: i128,
    pub platform_share_bps: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct YieldClaimSettled {
    #[topic]
    pub claim_id: u64,
    #[topic]
    pub position_id: u64,
    pub loan_id: u64,
    pub depositor: Address,
    pub basis: i128,
    pub amount_out: i128,
    pub realized_yield: i128,
    pub platform_share: i128,
    pub depositor_share: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParamsUpdated {
    pub params: LoanParams,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OperatorChanged {
    #[topic]
    pub operator: Address,
    pub enabled: bool,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PausedChanged {
    pub paused: bool,
}

#[contract]
pub struct LoanContract;

#[contractimpl]
impl LoanContract {
    pub fn initialize(
        env: Env,
        admin: Address,
        treasury: Address,
        history: Address,
        usdc: Address,
        params: LoanParams,
    ) {
        if env.storage().instance().has(&DataKey::Admin) {
            panic_with_error!(&env, Error::YaInicializado);
        }
        Self::validar_params(&env, &params);
        let s = env.storage().instance();
        s.set(&DataKey::Admin, &admin);
        s.set(&DataKey::Treasury, &treasury);
        s.set(&DataKey::History, &history);
        s.set(&DataKey::Usdc, &usdc);
        s.set(&DataKey::Params, &params);
        s.set(&DataKey::Paused, &false);
        s.set(&DataKey::NextPositionId, &1u64);
        s.set(&DataKey::NextLoanId, &1u64);
        Self::extender_instancia(&env);
        ParamsUpdated { params }.publish(&env);
    }

    // --- Administración (solo admin) ---

    /// Cambia los parámetros globales. Los préstamos abiertos conservan los suyos.
    pub fn set_params(env: Env, params: LoanParams) {
        Self::require_admin(&env);
        Self::validar_params(&env, &params);
        env.storage().instance().set(&DataKey::Params, &params);
        ParamsUpdated { params }.publish(&env);
    }

    /// Configura una sola bóveda DeFindex cuyo único activo sea el USDC del
    /// contrato. La dirección queda fija para no dejar participaciones varadas.
    pub fn set_yield_vault(env: Env, vault: Address) {
        Self::require_admin(&env);
        let storage = env.storage().instance();
        if storage.has(&DataKey::YieldVault) {
            panic_with_error!(&env, Error::BovedaYaConfigurada);
        }
        let assets: Vec<Map<Symbol, Val>> = env.invoke_contract(
            &vault,
            &Symbol::new(&env, "get_assets"),
            Vec::<Val>::new(&env),
        );
        if assets.len() != 1 {
            panic_with_error!(&env, Error::BovedaIncompatible);
        }
        let asset = Self::asset_address_from_map(&env, &assets.get(0).unwrap());
        if asset != Self::usdc_address(&env) {
            panic_with_error!(&env, Error::BovedaIncompatible);
        }
        storage.set(&DataKey::YieldVault, &vault);
        YieldVaultConfigured { vault, asset }.publish(&env);
    }

    /// Devuelve la bóveda DeFindex configurada, si la integración está habilitada.
    pub fn get_yield_vault(env: Env) -> Option<Address> {
        env.storage().instance().get(&DataKey::YieldVault)
    }

    /// Devuelve las reservas, participaciones y rescates pendientes de una posición.
    pub fn get_yield_position(env: Env, position_id: u64) -> Option<YieldPositionState> {
        env.storage()
            .persistent()
            .get(&DataKey::YieldPosition(position_id))
    }

    /// Devuelve un reclamo de rendimiento aún no rescatado.
    pub fn get_yield_claim(env: Env, claim_id: u64) -> Option<YieldClaim> {
        env.storage()
            .persistent()
            .get(&DataKey::YieldClaim(claim_id))
    }

    /// Rescata las participaciones de un reclamo y reparte solo la ganancia
    /// positiva realizada. Una pérdida queda a cargo del depositante.
    pub fn claim_collateral(env: Env, depositor: Address, claim_id: u64) -> i128 {
        depositor.require_auth();
        Self::extender_instancia(&env);
        let claim: YieldClaim = env
            .storage()
            .persistent()
            .get(&DataKey::YieldClaim(claim_id))
            .unwrap_or_else(|| panic_with_error!(&env, Error::ReclamoNoExiste));
        if claim.depositor != depositor {
            panic_with_error!(&env, Error::NoAutorizado);
        }

        let vault = Self::yield_vault(&env);
        let amounts_min = vec![&env, 1_i128];
        let loan = env.current_contract_address();
        let args: Vec<Val> = (claim.shares, amounts_min, loan.clone()).into_val(&env);
        let amounts: Vec<i128> = env.invoke_contract(&vault, &Symbol::new(&env, "withdraw"), args);
        if amounts.len() != 1 {
            panic_with_error!(&env, Error::RescateNoDisponible);
        }
        let amount_out = amounts.get(0).unwrap();
        if amount_out <= 0 {
            panic_with_error!(&env, Error::RescateNoDisponible);
        }

        let realized_yield = (amount_out - claim.basis).max(0);
        let platform_share = realized_yield * claim.platform_share_bps as i128 / BPS;
        let depositor_share = amount_out - platform_share;
        let usdc = Self::usdc(&env);
        if platform_share > 0 {
            usdc.transfer(
                &env.current_contract_address(),
                &Self::read_treasury(&env),
                &platform_share,
            );
        }
        usdc.transfer(
            &env.current_contract_address(),
            &depositor,
            &depositor_share,
        );

        let mut state = Self::cargar_estado_rendimiento(&env, claim.position_id);
        state.pending_shares -= claim.shares;
        state.pending_basis -= claim.basis;
        let mut claim_ids = Vec::new(&env);
        for id in state.claim_ids.iter() {
            if id != claim_id {
                claim_ids.push_back(id);
            }
        }
        state.claim_ids = claim_ids;
        state.yield_accrued += realized_yield;
        state.yield_to_depositor += realized_yield - platform_share;
        env.storage()
            .persistent()
            .set(&DataKey::YieldPosition(claim.position_id), &state);
        Self::extender(&env, &DataKey::YieldPosition(claim.position_id));
        env.storage()
            .persistent()
            .remove(&DataKey::YieldClaim(claim_id));
        YieldClaimSettled {
            claim_id,
            position_id: claim.position_id,
            loan_id: claim.loan_id,
            depositor: depositor.clone(),
            basis: claim.basis,
            amount_out,
            realized_yield,
            platform_share,
            depositor_share,
        }
        .publish(&env);
        depositor_share
    }

    pub fn set_operator(env: Env, operator: Address, enabled: bool) {
        Self::require_admin(&env);
        let key = DataKey::Operator(operator.clone());
        if enabled {
            env.storage().persistent().set(&key, &true);
            Self::extender(&env, &key);
        } else {
            env.storage().persistent().remove(&key);
        }
        OperatorChanged { operator, enabled }.publish(&env);
    }

    pub fn set_treasury(env: Env, treasury: Address) {
        Self::require_admin(&env);
        env.storage().instance().set(&DataKey::Treasury, &treasury);
    }

    pub fn pause(env: Env) {
        Self::require_admin(&env);
        env.storage().instance().set(&DataKey::Paused, &true);
        PausedChanged { paused: true }.publish(&env);
    }

    pub fn unpause(env: Env) {
        Self::require_admin(&env);
        env.storage().instance().set(&DataKey::Paused, &false);
        PausedChanged { paused: false }.publish(&env);
    }

    pub fn upgrade(env: Env, wasm_hash: BytesN<32>) {
        Self::require_admin(&env);
        env.deployer()
            .update_current_contract(ContractExecutable::Wasm(wasm_hash));
    }

    // --- Operación ---

    /// Bloquea garantía en USDC a favor de `borrower`. Firma el depositante
    /// (estudiante o garante). El único activo aceptado es el USDC
    /// configurado al inicializar.
    pub fn deposit_collateral(
        env: Env,
        depositor: Address,
        borrower: Address,
        amount: i128,
    ) -> u64 {
        depositor.require_auth();
        Self::require_not_paused(&env);
        if amount <= 0 {
            panic_with_error!(&env, Error::MontoInvalido);
        }
        Self::usdc(&env).transfer(&depositor, &env.current_contract_address(), &amount);

        let id = Self::siguiente_id(&env, DataKey::NextPositionId);
        let position = Position {
            id,
            depositor: depositor.clone(),
            borrower: borrower.clone(),
            amount,
            locked: amount,
            loan_id: None,
            status: PositionStatus::Open,
        };
        Self::guardar_posicion(&env, &position);
        CollateralDeposited {
            position_id: id,
            borrower,
            depositor,
            amount,
        }
        .publish(&env);
        id
    }

    /// Devuelve al depositante una garantía cuyo préstamo nunca se abrió.
    pub fn withdraw_unused(env: Env, depositor: Address, position_id: u64) {
        depositor.require_auth();
        Self::require_not_paused(&env);
        let mut position = Self::cargar_posicion(&env, position_id);
        if position.depositor != depositor {
            panic_with_error!(&env, Error::NoAutorizado);
        }
        if position.status != PositionStatus::Open {
            panic_with_error!(&env, Error::EstadoInvalido);
        }
        let monto = position.locked;
        Self::usdc(&env).transfer(&env.current_contract_address(), &depositor, &monto);
        position.locked = 0;
        position.status = PositionStatus::Closed;
        Self::guardar_posicion(&env, &position);
        CollateralReturned {
            position_id,
            depositor,
            amount: monto,
        }
        .publish(&env);
    }

    /// Abre un préstamo contra una posición. Firman un operator y el
    /// prestatario. La treasury desembolsa `capital - comisión`.
    pub fn open_loan(
        env: Env,
        operator: Address,
        position_id: u64,
        principal: i128,
        installments: u32,
        first_due_ts: u64,
        period_seconds: u64,
    ) -> u64 {
        operator.require_auth();
        Self::require_not_paused(&env);
        if !Self::is_operator(env.clone(), operator) {
            panic_with_error!(&env, Error::NoAutorizado);
        }
        let mut position = Self::cargar_posicion(&env, position_id);
        if position.status != PositionStatus::Open {
            panic_with_error!(&env, Error::EstadoInvalido);
        }
        position.borrower.require_auth();

        let p = Self::get_params(env.clone());
        let now = env.ledger().timestamp();
        if principal < p.min_principal
            || principal > p.max_principal
            || installments == 0
            || installments > p.max_installments
        {
            panic_with_error!(&env, Error::FueraDeLimites);
        }
        if period_seconds == 0 || first_due_ts <= now || principal < installments as i128 {
            panic_with_error!(&env, Error::ParametrosInvalidos);
        }
        // LTV: capital <= garantía * max_ltv_bps / 10000
        if principal * BPS > position.locked * p.max_ltv_bps as i128 {
            panic_with_error!(&env, Error::ExcedeLtv);
        }

        // Desembolso desde el pool: la comisión se queda en la treasury.
        let fee = principal * p.origination_fee_bps as i128 / BPS;
        let neto = principal - fee;
        let treasury = Self::read_treasury(&env);
        if Self::pool_available(env.clone()) < neto {
            panic_with_error!(&env, Error::PoolInsuficiente);
        }
        Self::usdc(&env).transfer_from(
            &env.current_contract_address(),
            &treasury,
            &position.borrower,
            &neto,
        );

        let id = Self::siguiente_id(&env, DataKey::NextLoanId);
        let mut loan = Loan {
            id,
            position_id,
            borrower: position.borrower.clone(),
            depositor: position.depositor.clone(),
            principal,
            origination_fee: fee,
            disbursed: neto,
            principal_paid: 0,
            interest_accrued: 0,
            interest_paid: 0,
            collateral_initial: position.locked,
            collateral_released: 0,
            installments,
            installments_paid: 0,
            first_due_ts,
            period_seconds,
            periods_accrued: 0,
            opened_at: now,
            terms: LoanTerms {
                max_ltv_bps: p.max_ltv_bps,
                rate_bps: p.rate_bps,
                origination_fee_bps: p.origination_fee_bps,
                late_fee_bps: p.late_fee_bps,
                grace_seconds: p.grace_seconds,
            },
            status: LoanStatus::Active,
        };
        // Devenga el interés del primer periodo.
        Self::devengar(&mut loan, now);
        Self::guardar_prestamo(&env, &loan);

        position.loan_id = Some(id);
        position.status = PositionStatus::InUse;
        Self::guardar_posicion(&env, &position);

        LoanOpened {
            loan_id: id,
            borrower: loan.borrower.clone(),
            position_id,
            depositor: loan.depositor.clone(),
            principal,
            origination_fee: fee,
            disbursed: neto,
            collateral: loan.collateral_initial,
            installments,
            first_due_ts,
            period_seconds,
            rate_bps: p.rate_bps,
        }
        .publish(&env);
        Self::iniciar_rendimiento(&env, &loan, &position, p.yield_share_platform_bps);
        id
    }

    /// Paga interés y/o capital en USDC. Puede pagar el estudiante o su
    /// garante (firma quien paga). Todo va a la treasury; el capital libera
    /// garantía proporcional al depositante.
    pub fn repay(env: Env, payer: Address, loan_id: u64, principal: i128, interest: i128) {
        payer.require_auth();
        Self::require_not_paused(&env);
        let mut loan = Self::cargar_prestamo_activo(&env, loan_id);
        let now = env.ledger().timestamp();
        Self::devengar(&mut loan, now);

        if principal < 0 || interest < 0 || principal + interest == 0 {
            panic_with_error!(&env, Error::MontoInvalido);
        }
        let interes_pendiente = loan.interest_accrued - loan.interest_paid;
        if interest > interes_pendiente || principal > loan.principal - loan.principal_paid {
            panic_with_error!(&env, Error::ExcedeDeuda);
        }
        if principal > 0 && interest != interes_pendiente {
            panic_with_error!(&env, Error::InteresPendiente);
        }

        Self::usdc(&env).transfer(&payer, &Self::read_treasury(&env), &(principal + interest));

        let on_time = now <= Self::vencimiento_siguiente(&loan);
        loan.interest_paid += interest;
        loan.principal_paid += principal;
        let saldado = loan.principal_paid == loan.principal;

        // Cuotas completadas por el capital pagado; cada una va al historial.
        let previas = loan.installments_paid;
        let completas = if saldado {
            loan.installments
        } else {
            let por_cuota = loan.principal / loan.installments as i128;
            ((loan.principal_paid / por_cuota) as u32).min(loan.installments - 1)
        };
        loan.installments_paid = completas;
        let history = Self::history(&env);
        let mut k = previas + 1;
        while k <= completas {
            history.record_payment(
                &loan.borrower,
                &loan_id,
                &(now <= Self::vencimiento_cuota(&loan, k)),
                &(saldado && k == completas),
            );
            k += 1;
        }

        PaymentRecorded {
            loan_id,
            borrower: loan.borrower.clone(),
            payer,
            principal,
            interest,
            on_time,
        }
        .publish(&env);

        // Solo el capital libera garantía.
        let mut position = Self::cargar_posicion(&env, loan.position_id);
        let liberar =
            Self::garantia_objetivo(&loan, loan.principal_paid) - loan.collateral_released;
        if liberar > 0 {
            loan.collateral_released += liberar;
            position.locked -= liberar;
            if let Some(mut estado) = env
                .storage()
                .persistent()
                .get::<_, YieldPositionState>(&DataKey::YieldPosition(position.id))
            {
                let reserva_requerida = if saldado {
                    0
                } else {
                    Self::reserva_liquidacion_maxima(&loan)
                };
                let tiene_participaciones = estado.invested_basis > 0;
                if tiene_participaciones && estado.reserve < reserva_requerida {
                    panic_with_error!(&env, Error::ReservaInsuficiente);
                }
                let disponible = if tiene_participaciones {
                    estado.reserve - reserva_requerida
                } else {
                    estado.reserve
                };
                let liberar_liquido = liberar.min(disponible);
                if liberar_liquido > 0 {
                    Self::usdc(&env).transfer(
                        &env.current_contract_address(),
                        &loan.depositor,
                        &liberar_liquido,
                    );
                    estado.reserve -= liberar_liquido;
                    CollateralReleased {
                        loan_id,
                        depositor: loan.depositor.clone(),
                        amount: liberar_liquido,
                    }
                    .publish(&env);
                }
                let base_pendiente = liberar - liberar_liquido;
                if base_pendiente > 0 {
                    Self::crear_reclamo_rendimiento(
                        &env,
                        &mut estado,
                        &position,
                        loan_id,
                        base_pendiente,
                    );
                }
                env.storage()
                    .persistent()
                    .set(&DataKey::YieldPosition(position.id), &estado);
                Self::extender(&env, &DataKey::YieldPosition(position.id));
            } else {
                Self::usdc(&env).transfer(
                    &env.current_contract_address(),
                    &loan.depositor,
                    &liberar,
                );
                CollateralReleased {
                    loan_id,
                    depositor: loan.depositor.clone(),
                    amount: liberar,
                }
                .publish(&env);
            }
        }

        // Invariante: bloqueado * LTV >= deuda * 10000.
        let deuda = loan.principal - loan.principal_paid;
        if position.locked * (loan.terms.max_ltv_bps as i128) < deuda * BPS {
            panic_with_error!(&env, Error::InvarianteViolado);
        }

        if saldado {
            loan.status = LoanStatus::Repaid;
            position.status = PositionStatus::Closed;
            LoanRepaid {
                loan_id,
                borrower: loan.borrower.clone(),
            }
            .publish(&env);
        }
        Self::guardar_posicion(&env, &position);
        Self::guardar_prestamo(&env, &loan);
    }

    /// Ejecuta la garantía de un préstamo vencido y fuera de gracia.
    /// Puede llamarlo el admin o un operator.
    pub fn liquidate(env: Env, caller: Address, loan_id: u64) {
        caller.require_auth();
        Self::require_not_paused(&env);
        if caller != Self::read_admin(&env) && !Self::is_operator(env.clone(), caller) {
            panic_with_error!(&env, Error::NoAutorizado);
        }
        let mut loan = Self::cargar_prestamo_activo(&env, loan_id);
        let now = env.ledger().timestamp();
        if now <= Self::vencimiento_siguiente(&loan) + loan.terms.grace_seconds {
            panic_with_error!(&env, Error::SinMora);
        }
        Self::devengar(&mut loan, now);

        let principal_due = loan.principal - loan.principal_paid;
        let interest_due = loan.interest_accrued - loan.interest_paid;
        let late_fee = Self::recargo(&loan, now);
        let adeudado = principal_due + interest_due + late_fee;

        let mut position = Self::cargar_posicion(&env, loan.position_id);
        let bloqueado = position.locked;
        let mut estado_rendimiento = env
            .storage()
            .persistent()
            .get::<_, YieldPositionState>(&DataKey::YieldPosition(position.id));
        let tomar = if let Some(estado) = &estado_rendimiento {
            if estado.invested_basis > 0 && adeudado > estado.reserve {
                panic_with_error!(&env, Error::ReservaInsuficiente);
            }
            adeudado.min(estado.reserve).min(bloqueado)
        } else {
            adeudado.min(bloqueado)
        };

        let usdc = Self::usdc(&env);
        if tomar > 0 {
            usdc.transfer(
                &env.current_contract_address(),
                &Self::read_treasury(&env),
                &tomar,
            );
        }
        if let Some(mut estado) = estado_rendimiento.take() {
            let devolver_liquido = estado.reserve - tomar;
            if devolver_liquido > 0 {
                usdc.transfer(
                    &env.current_contract_address(),
                    &position.depositor,
                    &devolver_liquido,
                );
                CollateralReturned {
                    position_id: position.id,
                    depositor: position.depositor.clone(),
                    amount: devolver_liquido,
                }
                .publish(&env);
            }
            estado.reserve = 0;
            if estado.invested_basis > 0 {
                let base_pendiente = estado.invested_basis;
                Self::crear_reclamo_rendimiento(
                    &env,
                    &mut estado,
                    &position,
                    loan_id,
                    base_pendiente,
                );
            }
            env.storage()
                .persistent()
                .set(&DataKey::YieldPosition(position.id), &estado);
            Self::extender(&env, &DataKey::YieldPosition(position.id));
        } else {
            let devolver = bloqueado - tomar;
            if devolver > 0 {
                usdc.transfer(
                    &env.current_contract_address(),
                    &position.depositor,
                    &devolver,
                );
                CollateralReturned {
                    position_id: position.id,
                    depositor: position.depositor.clone(),
                    amount: devolver,
                }
                .publish(&env);
            }
        }

        position.locked = 0;
        position.status = PositionStatus::Closed;
        Self::guardar_posicion(&env, &position);

        loan.collateral_released = loan.collateral_initial;
        loan.status = LoanStatus::Liquidated;
        Self::guardar_prestamo(&env, &loan);

        Self::history(&env).record_default(&loan.borrower, &loan_id);

        LoanLiquidated {
            loan_id,
            borrower: loan.borrower.clone(),
            principal_due,
            interest_due,
            late_fee,
            taken: tomar,
        }
        .publish(&env);
    }

    /// Renueva la vida (TTL) de un préstamo y su garantía para que no se
    /// archiven mientras siga activo. Cualquiera puede llamarlo; no cambia
    /// ningún dato. Funciona también con la plataforma en pausa.
    pub fn bump(env: Env, loan_id: u64) {
        let loan: Loan = env
            .storage()
            .persistent()
            .get(&DataKey::Loan(loan_id))
            .unwrap_or_else(|| panic_with_error!(&env, Error::PrestamoNoExiste));
        Self::extender_prestamo(&env, &loan);
        Self::extender_instancia(&env);
    }

    // --- Lecturas ---

    pub fn get_loan(env: Env, loan_id: u64) -> Option<Loan> {
        env.storage().persistent().get(&DataKey::Loan(loan_id))
    }

    pub fn get_position(env: Env, position_id: u64) -> Option<Position> {
        env.storage()
            .persistent()
            .get(&DataKey::Position(position_id))
    }

    pub fn get_params(env: Env) -> LoanParams {
        env.storage()
            .instance()
            .get(&DataKey::Params)
            .unwrap_or_else(|| panic_with_error!(&env, Error::NoInicializado))
    }

    /// Garantía que se liberaría si hoy se pagara `principal` de capital.
    pub fn quote_release(env: Env, loan_id: u64, principal: i128) -> i128 {
        let loan = Self::cargar_prestamo_activo(&env, loan_id);
        let pagado = (loan.principal_paid + principal).min(loan.principal);
        Self::garantia_objetivo(&loan, pagado) - loan.collateral_released
    }

    /// Lo que se adeuda hoy: interés devengado, capital de la próxima cuota,
    /// lo vencido y si ya se puede liquidar.
    pub fn quote_next_payment(env: Env, loan_id: u64) -> PaymentQuote {
        let mut loan = Self::cargar_prestamo_activo(&env, loan_id);
        let now = env.ledger().timestamp();
        Self::devengar(&mut loan, now);
        let vence = Self::vencimiento_siguiente(&loan);
        let objetivo_cuota = Self::capital_acumulado_cuota(&loan, loan.installments_paid + 1);
        PaymentQuote {
            interest_due: loan.interest_accrued - loan.interest_paid,
            principal_outstanding: loan.principal - loan.principal_paid,
            next_installment_principal: objetivo_cuota - loan.principal_paid,
            next_due_ts: vence,
            overdue_amount: Self::vencido(&loan, now),
            overdue: now > vence,
            liquidatable: now > vence + loan.terms.grace_seconds,
            late_fee: Self::recargo(&loan, now),
        }
    }

    /// ¿La próxima cuota impaga ya venció? (sin contar la gracia)
    pub fn is_overdue(env: Env, loan_id: u64) -> bool {
        match Self::get_loan(env.clone(), loan_id) {
            Some(loan) if loan.status == LoanStatus::Active => {
                env.ledger().timestamp() > Self::vencimiento_siguiente(&loan)
            }
            _ => false,
        }
    }

    /// USDC que el pool puede desembolsar hoy: el menor entre el saldo de
    /// la treasury y la allowance que otorgó a este contrato.
    pub fn pool_available(env: Env) -> i128 {
        let usdc = Self::usdc(&env);
        let treasury = Self::read_treasury(&env);
        let saldo = usdc.balance(&treasury);
        let allowance = usdc.allowance(&treasury, &env.current_contract_address());
        saldo.min(allowance)
    }

    pub fn is_operator(env: Env, operator: Address) -> bool {
        env.storage()
            .persistent()
            .get(&DataKey::Operator(operator))
            .unwrap_or(false)
    }

    pub fn is_paused(env: Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
    }

    pub fn get_admin(env: Env) -> Address {
        Self::read_admin(&env)
    }

    pub fn get_treasury(env: Env) -> Address {
        Self::read_treasury(&env)
    }

    pub fn get_usdc(env: Env) -> Address {
        Self::usdc_address(&env)
    }

    // --- Lógica interna ---

    fn iniciar_rendimiento(env: &Env, loan: &Loan, position: &Position, platform_share_bps: u32) {
        let vault = match Self::get_yield_vault(env.clone()) {
            Some(vault) => vault,
            None => return,
        };
        let reserva_calculada = Self::reserva_liquidacion_maxima(loan);
        let monto_invertible = (position.locked - reserva_calculada).max(0);
        let puede_invertir = monto_invertible >= 1_001;
        let mut estado = YieldPositionState {
            reserve: if puede_invertir {
                reserva_calculada
            } else {
                position.locked
            },
            invested_shares: 0,
            invested_basis: 0,
            pending_shares: 0,
            pending_basis: 0,
            claim_ids: Vec::new(env),
            yield_accrued: 0,
            yield_to_depositor: 0,
            platform_share_bps,
        };
        if puede_invertir {
            let shares = Self::depositar_en_boveda(env, &vault, monto_invertible);
            estado.invested_shares = shares;
            estado.invested_basis = monto_invertible;
        }
        env.storage()
            .persistent()
            .set(&DataKey::YieldPosition(position.id), &estado);
        Self::extender(env, &DataKey::YieldPosition(position.id));
        YieldPositionFunded {
            position_id: position.id,
            loan_id: loan.id,
            liquid_reserve: estado.reserve,
            invested_basis: estado.invested_basis,
            shares: estado.invested_shares,
        }
        .publish(env);
    }

    fn depositar_en_boveda(env: &Env, vault: &Address, amount: i128) -> i128 {
        let usdc = Self::usdc_address(env);
        let loan = env.current_contract_address();
        let amounts = vec![env, amount];
        let amounts_min = vec![env, amount];
        let args: Vec<Val> = (amounts, amounts_min, loan.clone(), true).into_val(env);
        let auth = InvokerContractAuthEntry::Contract(SubContractInvocation {
            context: ContractContext {
                contract: usdc,
                fn_name: Symbol::new(env, "transfer"),
                args: (loan, vault.clone(), amount).into_val(env),
            },
            sub_invocations: Vec::new(env),
        });
        env.authorize_as_current_contract(vec![env, auth]);
        let (_, shares, _allocations): (Vec<i128>, i128, Val) =
            env.invoke_contract(vault, &Symbol::new(env, "deposit"), args);
        if shares <= 0 {
            panic_with_error!(env, Error::ParticipacionInsuficiente);
        }
        shares
    }

    fn crear_reclamo_rendimiento(
        env: &Env,
        estado: &mut YieldPositionState,
        position: &Position,
        loan_id: u64,
        basis: i128,
    ) -> u64 {
        if basis <= 0
            || estado.invested_basis <= 0
            || estado.invested_shares <= 0
            || basis > estado.invested_basis
        {
            panic_with_error!(env, Error::ParticipacionInsuficiente);
        }
        let shares = if basis == estado.invested_basis {
            estado.invested_shares
        } else {
            let producto = estado.invested_shares * basis;
            let base = producto / estado.invested_basis;
            if producto % estado.invested_basis == 0 {
                base
            } else {
                base + 1
            }
        };
        if shares <= 0 || shares > estado.invested_shares {
            panic_with_error!(env, Error::ParticipacionInsuficiente);
        }

        estado.invested_shares -= shares;
        estado.invested_basis -= basis;
        estado.pending_shares += shares;
        estado.pending_basis += basis;
        let id = Self::siguiente_id(env, DataKey::NextYieldClaimId);
        let claim = YieldClaim {
            id,
            position_id: position.id,
            loan_id,
            depositor: position.depositor.clone(),
            shares,
            basis,
            platform_share_bps: estado.platform_share_bps,
        };
        env.storage()
            .persistent()
            .set(&DataKey::YieldClaim(id), &claim);
        Self::extender(env, &DataKey::YieldClaim(id));
        estado.claim_ids.push_back(id);
        YieldClaimPending {
            claim_id: id,
            position_id: position.id,
            loan_id,
            depositor: position.depositor.clone(),
            basis,
            shares,
            platform_share_bps: estado.platform_share_bps,
        }
        .publish(env);
        id
    }

    fn cargar_estado_rendimiento(env: &Env, position_id: u64) -> YieldPositionState {
        env.storage()
            .persistent()
            .get(&DataKey::YieldPosition(position_id))
            .unwrap_or_else(|| panic_with_error!(env, Error::PosicionNoExiste))
    }

    fn yield_vault(env: &Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::YieldVault)
            .unwrap_or_else(|| panic_with_error!(env, Error::NoInicializado))
    }

    fn asset_address_from_map(env: &Env, record: &Map<Symbol, Val>) -> Address {
        let key_address = Symbol::new(env, "address");
        let key_asset = Symbol::new(env, "asset");
        let value = record
            .get(key_address)
            .or_else(|| record.get(key_asset))
            .unwrap_or_else(|| panic_with_error!(env, Error::BovedaIncompatible));
        Address::try_from_val(env, &value)
            .unwrap_or_else(|_| panic_with_error!(env, Error::BovedaIncompatible))
    }

    /// Reserva principal, interés de todos los periodos restantes y el
    /// recargo máximo. Solo el excedente sobre esta cifra puede invertirse.
    fn reserva_liquidacion_maxima(loan: &Loan) -> i128 {
        let capital_pendiente = loan.principal - loan.principal_paid;
        if capital_pendiente <= 0 {
            return 0;
        }
        let periodos_restantes = loan.installments.saturating_sub(loan.periods_accrued) as i128;
        let interes_por_periodo =
            capital_pendiente * loan.terms.rate_bps as i128 / BPS / MESES_POR_ANIO;
        let interes_futuro = interes_por_periodo * periodos_restantes;
        let interes_pendiente = loan.interest_accrued - loan.interest_paid + interes_futuro;
        let deuda_maxima = capital_pendiente + interes_pendiente;
        deuda_maxima + deuda_maxima * loan.terms.late_fee_bps as i128 / BPS
    }

    fn validar_params(env: &Env, p: &LoanParams) {
        let bps = BPS as u32;
        let ok = p.max_ltv_bps > 0
            && p.max_ltv_bps <= bps
            && p.rate_bps <= bps
            && p.origination_fee_bps < bps
            && p.late_fee_bps <= bps
            && p.yield_share_platform_bps <= bps
            && p.min_principal > 0
            && p.min_principal <= p.max_principal
            && p.max_installments > 0;
        if !ok {
            panic_with_error!(env, Error::ParametrosInvalidos);
        }
    }

    /// Periodos iniciados a la fecha `now`. El primero empieza al abrir; el
    /// periodo k+1 empieza apenas vence la cuota k.
    fn periodos_iniciados(loan: &Loan, now: u64) -> u64 {
        if now <= loan.first_due_ts {
            1
        } else {
            2 + (now - loan.first_due_ts - 1) / loan.period_seconds
        }
    }

    /// Cuotas cuyo vencimiento ya pasó a la fecha `now`.
    fn cuotas_vencidas(loan: &Loan, now: u64) -> u32 {
        let n = Self::periodos_iniciados(loan, now) - 1;
        n.min(loan.installments as u64) as u32
    }

    /// Devenga el interés de los periodos iniciados desde la última vez,
    /// sobre el saldo de capital vigente (que no cambió entre tanto).
    fn devengar(loan: &mut Loan, now: u64) {
        let saldo = loan.principal - loan.principal_paid;
        // El interés simple se limita a los periodos contratados; después
        // del vencimiento final crece el recargo, no el interés sin límite.
        let iniciados = Self::periodos_iniciados(loan, now).min(loan.installments as u64) as u32;
        if saldo <= 0 || iniciados <= loan.periods_accrued {
            return;
        }
        let nuevos = (iniciados - loan.periods_accrued) as i128;
        let por_periodo = saldo * loan.terms.rate_bps as i128 / BPS / MESES_POR_ANIO;
        loan.interest_accrued += por_periodo * nuevos;
        loan.periods_accrued = iniciados;
    }

    /// Lo vencido: capital de cuotas vencidas e impagas + interés pendiente.
    fn vencido(loan: &Loan, now: u64) -> i128 {
        let capital_exigible =
            Self::capital_acumulado_cuota(loan, Self::cuotas_vencidas(loan, now));
        let capital_vencido = (capital_exigible - loan.principal_paid).max(0);
        let interes = loan.interest_accrued - loan.interest_paid;
        if capital_vencido == 0 {
            0
        } else {
            capital_vencido + interes
        }
    }

    /// Recargo por mora: `late_fee_bps` sobre lo vencido.
    fn recargo(loan: &Loan, now: u64) -> i128 {
        Self::vencido(loan, now) * loan.terms.late_fee_bps as i128 / BPS
    }

    /// Garantía liberada acumulada que corresponde a `capital_pagado`.
    /// Entera (redondeo hacia abajo); al saldar se libera todo.
    fn garantia_objetivo(loan: &Loan, capital_pagado: i128) -> i128 {
        if capital_pagado >= loan.principal {
            loan.collateral_initial
        } else {
            capital_pagado * loan.collateral_initial / loan.principal
        }
    }

    /// Capital acumulado que debe estar pagado al completar la cuota `k`.
    fn capital_acumulado_cuota(loan: &Loan, k: u32) -> i128 {
        if k >= loan.installments {
            loan.principal
        } else {
            loan.principal / loan.installments as i128 * k as i128
        }
    }

    fn vencimiento_cuota(loan: &Loan, k: u32) -> u64 {
        loan.first_due_ts + (k.saturating_sub(1) as u64) * loan.period_seconds
    }

    fn vencimiento_siguiente(loan: &Loan) -> u64 {
        Self::vencimiento_cuota(loan, (loan.installments_paid + 1).min(loan.installments))
    }

    // --- Acceso a otros contratos y roles ---

    fn usdc_address(env: &Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::Usdc)
            .unwrap_or_else(|| panic_with_error!(env, Error::NoInicializado))
    }

    fn usdc(env: &Env) -> token::TokenClient<'_> {
        token::TokenClient::new(env, &Self::usdc_address(env))
    }

    fn history(env: &Env) -> HistoryClient<'_> {
        let addr: Address = env
            .storage()
            .instance()
            .get(&DataKey::History)
            .unwrap_or_else(|| panic_with_error!(env, Error::NoInicializado));
        HistoryClient::new(env, &addr)
    }

    fn read_admin(env: &Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::Admin)
            .unwrap_or_else(|| panic_with_error!(env, Error::NoInicializado))
    }

    fn read_treasury(env: &Env) -> Address {
        env.storage()
            .instance()
            .get(&DataKey::Treasury)
            .unwrap_or_else(|| panic_with_error!(env, Error::NoInicializado))
    }

    fn require_admin(env: &Env) {
        Self::read_admin(env).require_auth();
        Self::extender_instancia(env);
    }

    fn require_not_paused(env: &Env) {
        if Self::is_paused(env.clone()) {
            panic_with_error!(env, Error::Pausado);
        }
        Self::extender_instancia(env);
    }

    // --- Almacenamiento ---

    fn siguiente_id(env: &Env, key: DataKey) -> u64 {
        let id: u64 = env.storage().instance().get(&key).unwrap_or(1);
        env.storage().instance().set(&key, &(id + 1));
        id
    }

    fn cargar_posicion(env: &Env, id: u64) -> Position {
        env.storage()
            .persistent()
            .get(&DataKey::Position(id))
            .unwrap_or_else(|| panic_with_error!(env, Error::PosicionNoExiste))
    }

    fn cargar_prestamo_activo(env: &Env, id: u64) -> Loan {
        let loan: Loan = env
            .storage()
            .persistent()
            .get(&DataKey::Loan(id))
            .unwrap_or_else(|| panic_with_error!(env, Error::PrestamoNoExiste));
        if loan.status != LoanStatus::Active {
            panic_with_error!(env, Error::EstadoInvalido);
        }
        loan
    }

    fn guardar_posicion(env: &Env, p: &Position) {
        let key = DataKey::Position(p.id);
        env.storage().persistent().set(&key, p);
        Self::extender(env, &key);
    }

    fn guardar_prestamo(env: &Env, l: &Loan) {
        env.storage().persistent().set(&DataKey::Loan(l.id), l);
        Self::extender_prestamo(env, l);
    }

    fn extender(env: &Env, key: &DataKey) {
        Self::extender_hasta(env, key, TTL_EXTENDER_A);
    }

    fn extender_hasta(env: &Env, key: &DataKey, ledgers: u32) {
        env.storage()
            .persistent()
            .extend_ttl(key, ledgers.saturating_sub(DIA_EN_LEDGERS), ledgers);
    }

    /// Préstamo y posición viven al menos hasta el último vencimiento más la
    /// gracia (+30 días), con tope en el máximo de la red. Así un préstamo en
    /// mora sin movimiento sigue legible y liquidable.
    fn extender_prestamo(env: &Env, l: &Loan) {
        let ledgers = Self::ttl_prestamo(env, l);
        Self::extender_hasta(env, &DataKey::Loan(l.id), ledgers);
        Self::extender_hasta(env, &DataKey::Position(l.position_id), ledgers);
        if let Some(state) = env
            .storage()
            .persistent()
            .get::<_, YieldPositionState>(&DataKey::YieldPosition(l.position_id))
        {
            Self::extender(env, &DataKey::YieldPosition(l.position_id));
            for claim_id in state.claim_ids.iter() {
                Self::extender(env, &DataKey::YieldClaim(claim_id));
            }
        }
    }

    fn ttl_prestamo(env: &Env, l: &Loan) -> u32 {
        if l.status != LoanStatus::Active {
            return TTL_EXTENDER_A;
        }
        let fin = Self::vencimiento_cuota(l, l.installments).saturating_add(l.terms.grace_seconds);
        let restante = fin.saturating_sub(env.ledger().timestamp()) / SEGUNDOS_POR_LEDGER;
        let ledgers = (restante.min(u32::MAX as u64) as u32).saturating_add(TTL_EXTENDER_A);
        ledgers.min(env.storage().max_ttl())
    }

    fn extender_instancia(env: &Env) {
        env.storage()
            .instance()
            .extend_ttl(TTL_UMBRAL, TTL_EXTENDER_A);
    }
}

#[cfg(test)]
mod test;
