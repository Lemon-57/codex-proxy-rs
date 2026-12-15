import type { FleetReauthAccount } from '@/api'

export function supplierMatches(account: Pick<FleetReauthAccount, 'supplier'>, supplier: string) {
  return !supplier || account.supplier?.trim() === supplier
}

export function supplierNames(accounts: Array<Pick<FleetReauthAccount, 'supplier'>>) {
  return [
    ...new Set(accounts.map(account => account.supplier?.trim()).filter((name): name is string => !!name)),
  ]
    .sort((left, right) => left.localeCompare(right))
}
