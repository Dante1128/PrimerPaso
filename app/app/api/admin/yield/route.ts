import { Networks } from "@stellar/stellar-sdk";
import { ErrorApi, exigirUsuario, manejar } from "@/lib/comun/api";
import { leerEstadoDeFindex } from "@/lib/cadena/defindex";
import { USDC_CONTRACT_ID, NETWORK_PASSPHRASE } from "@/lib/cadena/stellar";

const cabecerasSinCache = { "Cache-Control": "no-store, max-age=0" };
const esContrato = (direccion: string) => /^C[A-Z2-7]{55}$/.test(direccion);

export const GET = manejar(async () => {
  await exigirUsuario(["admin"]);

  if (NETWORK_PASSPHRASE !== Networks.TESTNET) {
    return Response.json({
      configurado: false,
      red: "PUBLIC",
      mensaje: "El monitor de DeFindex está habilitado únicamente en Testnet.",
    }, { headers: cabecerasSinCache });
  }

  const vaultId = process.env.DEFINDEX_VAULT_CONTRACT_ID?.trim() ?? "";
  if (!vaultId || !USDC_CONTRACT_ID) {
    return Response.json({
      configurado: false,
      red: "TESTNET",
      mensaje: "Configura DEFINDEX_VAULT_CONTRACT_ID y NEXT_PUBLIC_USDC_CONTRACT_ID para habilitar la lectura.",
    }, { headers: cabecerasSinCache });
  }
  if (!esContrato(vaultId) || !esContrato(USDC_CONTRACT_ID)) {
    throw new ErrorApi("La dirección de la bóveda o del activo USDC no tiene un formato de contrato Stellar válido.", 500);
  }

  try {
    const estado = await leerEstadoDeFindex(vaultId, USDC_CONTRACT_ID);
    return Response.json({
      configurado: true,
      red: "TESTNET",
      vaultId,
      activoPrestamo: USDC_CONTRACT_ID,
      ...estado,
      consultadoEn: new Date().toISOString(),
    }, { headers: cabecerasSinCache });
  } catch {
    throw new ErrorApi("No se pudo leer la configuración y los saldos de DeFindex en Soroban. Revisa el contrato y vuelve a intentar.", 503);
  }
});
