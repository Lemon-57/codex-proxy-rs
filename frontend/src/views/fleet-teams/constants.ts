import type { FleetTeamMemberView, FleetTeamStatusKind } from './utils/teams'
import type { FleetTeamTeam } from '@/api'

import { defineTableColumns } from '@codex-proxy/ui'
import { computed } from 'vue'
import { t } from '@/i18n'
import { spaceLabels } from './utils/teams'

export const fleetTeamPageSizes = [20, 50, 100]

export const fleetTeamColumns = computed(() => defineTableColumns<FleetTeamTeam>([
  { key: 'selection', kind: 'selection', hideable: false },
  {
    key: 'identity',
    label: t('fleetTeams.fields.team'),
    kind: 'identity',
    size: 'xl',
    hideable: false,
  },
  {
    key: 'owner',
    label: t('fleetTeams.editor.ownerEmail'),
    kind: 'text',
    size: '2xl',
  },
  {
    key: 'status',
    label: t('fleetTeams.fields.status'),
    kind: 'status',
    size: '2xl',
    align: 'left',
  },
  {
    key: 'seats',
    label: t('fleetTeams.fields.seats'),
    kind: 'custom',
  },
  {
    key: 'rotationMode',
    label: t('fleetTeams.fields.rotationMode'),
    kind: 'status',
    size: 'lg',
    align: 'left',
  },
  {
    key: 'dailyRotation',
    label: t('fleetTeams.fields.dailyRotation'),
    kind: 'numeric',
    align: 'left',
  },
  {
    key: 'lastCheck',
    label: t('fleetTeams.fields.lastCheck'),
    kind: 'datetime',
    size: 'lg',
  },
  {
    key: 'refillProgress',
    label: t('fleetTeams.fields.lastRefill'),
    kind: 'custom',
    size: 'xl',
  },
  {
    key: 'actions',
    label: t('common.fields.actions'),
    kind: 'actions',
    size: 'lg',
    fixedWidth: true,
    hideable: false,
  },
]))

export const fleetTeamMemberColumns = computed(() => defineTableColumns<FleetTeamMemberView>([
  { key: 'selection', kind: 'selection', hideable: false },
  {
    key: 'email',
    label: t('fleetTeams.fields.email'),
    kind: 'identity',
    size: 'xl',
    hideable: false,
  },
  {
    key: 'role',
    label: t('fleetTeams.fields.role'),
    kind: 'status',
  },
  {
    key: 'seatType',
    label: t('fleetTeams.fields.seatType'),
    kind: 'status',
  },
  {
    key: 'joinedAt',
    label: t('fleetTeams.fields.joinedAt'),
    kind: 'datetime',
    size: 'md',
  },
  {
    key: 'quota5h',
    label: t('fleetTeams.fields.quota5h'),
    kind: 'numeric',
    size: 'sm',
  },
  {
    key: 'quota7d',
    label: t('fleetTeams.fields.quota7d'),
    kind: 'numeric',
    size: 'sm',
  },
  {
    key: 'membership',
    label: t('fleetTeams.memberStatus.membership'),
    kind: 'status',
    size: 'md',
  },
  {
    key: 'status',
    label: t('fleetTeams.memberStatus.account'),
    kind: 'status',
    size: 'md',
  },
  {
    key: 'gateway',
    label: t('fleetTeams.fields.gatewayAccount'),
    kind: 'custom',
    size: 'xl',
  },
  {
    key: 'actions',
    label: t('common.fields.actions'),
    kind: 'actions',
    size: 'lg',
    fixedWidth: true,
    hideable: false,
  },
]))

export const fleetTeamStatusFilterOptions = computed<Array<{ label: string, value: 'all' | FleetTeamStatusKind }>>(() => [
  {
    label: t('fleetTeams.filters.allStatuses'),
    value: 'all',
  },
  ...Object.entries(spaceLabels).map(([value, key]) => ({
    label: t(key),
    value: value as FleetTeamStatusKind,
  })),
])

export const fleetTeamRotationModeOptions = computed(() => [
  {
    label: t('fleetTeams.rotation.fixed'),
    value: 'fixed',
  },
  {
    label: t('fleetTeams.rotation.rotating'),
    value: 'rotating',
  },
])

export const fleetTeamInviteSeatTypeOptions = computed(() => [
  {
    label: t('fleetTeams.seatTypes.auto'),
    value: 'auto',
  },
  {
    label: t('fleetTeams.seatTypes.default'),
    value: 'default',
  },
  {
    label: t('fleetTeams.seatTypes.prolite'),
    value: 'prolite',
  },
  {
    label: t('fleetTeams.seatTypes.usageBased'),
    value: 'usage_based',
  },
])
