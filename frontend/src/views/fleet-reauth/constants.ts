import type { FleetReauthAccount } from '@/api'
import { defineTableColumns } from '@codex-proxy/ui'
import { computed } from 'vue'
import { t } from '@/i18n'

export const FLEET_REAUTH_ENABLE_BATCH = 100
export const FLEET_REAUTH_DELETE_BATCH = 100
export const fleetReauthConcurrencyPresets = [1, 2, 4, 6, 8, 10, 12, 16]
export const fleetReauthPageSizes = [10, 20, 50, 100]

export const fleetReauthColumns = computed(() => defineTableColumns<FleetReauthAccount>([
  {
    key: 'selection',
    kind: 'selection',
    hideable: false,
  },
  {
    key: 'identity',
    label: t('fleetReauth.table.columns.account'),
    kind: 'identity',
    minWidth: 260,
    hideable: false,
  },
  {
    key: 'plan',
    label: t('fleetReauth.table.columns.plan'),
    kind: 'status',
    width: 96,
  },
  {
    key: 'groups',
    label: t('fleetReauth.table.columns.groups'),
    kind: 'meta',
    width: 150,
  },
  {
    key: 'status',
    label: t('fleetReauth.table.columns.status'),
    kind: 'status',
    width: 126,
  },
  {
    key: 'supplier',
    label: t('fleetReauth.table.columns.supplier'),
    kind: 'meta',
    width: 148,
  },
  {
    key: 'manualExpiry',
    label: t('fleetReauth.table.columns.expiry'),
    kind: 'datetime',
    width: 112,
  },
  {
    key: 'lastUsed',
    label: t('fleetReauth.table.columns.lastUsed'),
    kind: 'datetime',
    width: 124,
  },
  {
    key: 'result',
    label: t('fleetReauth.table.columns.result'),
    kind: 'custom',
    minWidth: 280,
  },
  {
    key: 'actions',
    label: t('fleetReauth.table.columns.actions'),
    kind: 'actions',
    width: 116,
    align: 'center',
    hideable: false,
  },
]))
