# Fase 2: rendimiento de la garantía

## Objetivo

Permitir que una parte elegible de la garantía genere rendimiento en Stellar
Testnet mediante una bóveda DeFindex con una estrategia Blend. El reparto de
referencia es 75% del rendimiento neto realizado para el depositante y 25% para
PrimerPaso (`yield_share_platform_bps = 2500`). El rendimiento es variable y no
se debe presentar como una tasa garantizada.

Esta fase no cambia la red Testnet a Mainnet ni mueve fondos reales.

## Estado actual del software

- `deposit_collateral` guarda USDC dentro del contrato `loan`.
- `repay` devuelve la garantía proporcional al capital pagado dentro de la
  misma transacción. El pago final devuelve todo el saldo restante.
- `liquidate` también necesita que el USDC de garantía esté disponible en el
  contrato para cobrar la deuda y devolver el remanente.
- El contrato ya incluye `yield_share_platform_bps`, pero todavía no invierte
  activos ni contabiliza rendimientos.
- PostgreSQL ya tiene `yield_accrued`, `yield_to_depositor` y el tipo de ingreso
  `yield_share`; esos campos aún no representan un flujo de rendimiento real.
- **Monitor administrativo de solo lectura implementado el 6 de diciembre de
  2026:** la pestaña Rendimiento consulta `get_assets()` y
  `fetch_total_managed_funds()` por simulación Soroban, y muestra activo,
  estrategia, pausa, saldo líquido e invertido. El endpoint exige rol admin,
  no almacena la respuesta en caché y se habilita en Testnet configurando
  `DEFINDEX_VAULT_CONTRACT_ID`. Compara el activo de la bóveda con el USDC del
  préstamo y advierte si no coinciden. No deposita fondos, no invierte
  garantías y no estima APY.

## Decisión de integración

Usar DeFindex como bóveda de integración y seleccionar una estrategia Blend
compatible con el activo del préstamo. La lista de estrategias de una bóveda
queda definida al crearla; por eso el activo, la estrategia, las comisiones y
las direcciones deben verificarse antes de configurar el contrato. Las
direcciones de Testnet no se deben fijar como permanentes.

El objetivo 75/25 se aplicará al saldo que sea seguro invertir, no se tratará
como una garantía de liquidez. El 25% líquido por sí solo no alcanza para
asegurar una devolución inmediata: hoy el contrato permite que un préstamo se
pague por completo en una sola operación y libere el 100% de la garantía.
Además, la documentación de Blend condiciona los retiros a la liquidez
disponible del pool. Por tanto, la integración no debe invertir garantía activa
hasta que exista una política compatible con esa obligación.

La primera implementación debe elegir y hacer explícito uno de estos modelos:

1. **Rescate síncrono:** cada pago y liquidación pueden recuperar en la misma
   transacción el USDC necesario. La garantía solo se contabiliza por el valor
   conservador que se pueda rescatar en ese momento.
2. **Liberación pendiente:** el pago de la deuda se confirma aunque una parte
   de la garantía no pueda rescatarse inmediatamente; esa parte queda como un
   derecho pendiente identificable para el depositante y se completa cuando
   la estrategia devuelve liquidez.

No se mezclan ambos modelos implícitamente. La interfaz debe mostrar claramente
si una devolución es inmediata o está pendiente.

## Reglas contables

- Solo se reparte rendimiento positivo neto que ya se haya realizado y
  recibido en USDC.
- El principal de la garantía no es ingreso y no genera comisión de la
  plataforma.
- Una pérdida reduce el valor de los activos atribuibles a la estrategia; no
  genera un cargo de rendimiento para PrimerPaso.
- El porcentaje de plataforma se fija para cada posición o préstamo al iniciar
  la exposición. Cambiar la configuración global no modifica posiciones
  existentes.
- El indexador debe procesar depósitos, rescates y reparto de manera
  idempotente, vinculados a su hash de transacción.
- No se registra como rendimiento el APY estimado ni la apreciación no
  rescatada de una posición.

## Entregables de software

1. **Compatibilidad Testnet:** confirmar que el USDC usado por PrimerPaso es el
   activo aceptado por la bóveda y la estrategia elegidas; verificar límites,
   comisiones, configuración de roles y ruta de rescate.
2. **Modelo de liquidez:** implementar y documentar el modelo síncrono o el de
   liberación pendiente antes de invertir garantía activa.
3. **Adaptador Soroban:** permitir únicamente la bóveda y estrategia
   configuradas; registrar participaciones por posición, pausas, depósitos,
   rescates, valor recuperable y errores de estrategia.
4. **Contabilidad e indexación:** agregar una migración nueva para el estado
   necesario; conservar el historial existente y hacer idempotente el registro
   del rendimiento realizado y su reparto.
5. **Operación y panel:** el monitor de solo lectura ya muestra activo,
   estrategia, pausa, saldo líquido e invertido, y compatibilidad con el USDC
   del préstamo. Aún faltan valor rescatable, rendimiento realizado, reparto
   y estado de rescates pendientes. El APY se presentará como
   histórico/variable, nunca como promesa.
6. **Aceptación en Testnet:** probar depósito, apertura, pago parcial, pago
   total, mora, liquidación, rescate pausado, falta de liquidez, pérdida y
   recuperación. No desplegar en Mainnet sin revisión independiente.

## Bloqueos identificados

- **Compatibilidad comprobada el 6 de diciembre de 2026:** el contrato actual
  de préstamo usa el USDC de prueba de PrimerPaso
  (`CAPMNKFCRHNSIVOSQU3M65NEOYTYWT5VZJXQT5YAG3LYKKKMMZGKDX7J`). Una llamada
  simulada y de solo lectura a `get_assets()` de la [bóveda DeFindex USDC de
  Testnet](https://stellar.expert/explorer/testnet/contract/CBMVK2JK6NTOT2O4HNQAIQFJY232BHKGLIMXDVQVHIIZKDACXDFZDWHN)
  devolvió como activo `CAQCFVLOBK5GIULPNZRGATJJMIZL5BSP7X5YJVMGCPTUEPFM4AVSRCJU`
  y como estrategia `CALLOM5I7XLQPPOPQMYAHUWW4N7O3JKT42KQ4ASEEVBXDJQNJOALFSUY`
  (`USDC Blend Strategy`). Son dos contratos de activo diferentes; el préstamo
  existente no puede usar esa bóveda con su configuración actual.
- Una segunda simulación de solo lectura (`fetch_total_managed_funds`) informó
  4.510,3129606 USDC en el saldo líquido de la bóveda y cero invertido en la
  estrategia. Por eso este estado confirma el activo, pero todavía no demuestra
  que una retirada desde Blend pueda completarse cuando los fondos estén
  invertidos.
- La siguiente prueba necesita un despliegue aislado de `loan` inicializado
  con el activo de la bóveda, o una estrategia/pool compatible con el activo
  actual. Se conserva el despliegue existente como referencia y no se cambia
  su `NEXT_PUBLIC_USDC_CONTRACT_ID`.
- El faucet actual de la app acuña el token propio de PrimerPaso mediante
  `USDC_ISSUER_SECRET`; no puede financiar cuentas con el activo BlendUSDC.
  La prueba aislada debe usar el faucet de Blend o una ruta de fondeo separada.
- Antes de una prueba integrada hace falta verificar en cadena la bóveda,
  estrategia, activo, roles y capacidad de rescate del despliegue Testnet
  vigente. La guía de DeFindex anuncia el próximo reinicio de Testnet para el
  16 de diciembre de 2026; las direcciones de arriba son temporales y se deben
  verificar de nuevo después del reinicio.

## Referencias técnicas

- [Integración de Blend: selección de pool, datos y depósitos/retiros](https://docs.blend.capital/tech-docs/integrations/integrate-pool)
- [Retiros de Blend y disponibilidad de liquidez](https://docs.blend.capital/users/lending-borrowing/lending)
- [DeFindex Sandbox: activo, red y contratos Testnet](https://docs.defindex.io/integration-guide/sandbox)
- [Bóvedas DeFindex: estrategias, retiros y rescates](https://docs.defindex.io/products/vaults)
- [Riesgos y auditorías de DeFindex](https://docs.defindex.io/advanced-documentation/risks-and-audits)
