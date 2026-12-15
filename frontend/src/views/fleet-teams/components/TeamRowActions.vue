<script setup lang="ts">
import type { FleetTeamTeam } from '@/api'

import { ZIconButton, ZMenuItem } from '@codex-proxy/ui'
import { Activity, KeyRound, Pencil, RefreshCw, Sparkles, Trash2, UserMinus, Users } from '@lucide/vue'
import { useI18n } from 'vue-i18n'
import RowActionMenu from '@/components/RowActionMenu.vue'

defineProps<{
  team: FleetTeamTeam
  busy: boolean
}>()

const emit = defineEmits<{
  detail: []
  edit: []
  sync: []
  check: []
  refill: []
  fill: []
  recover: []
  delete: []
}>()

const { t } = useI18n({ useScope: 'global' })
</script>

<template>
  <div class="flex items-center gap-0.5">
    <ZIconButton
      size="small"
      :aria-label="t('fleetTeams.row.details')"
      :disabled="busy"
      @click.stop="emit('detail')"
    >
      <Users class="size-3.5 text-z-link" />
    </ZIconButton>
    <ZIconButton
      size="small"
      :aria-label="t('fleetTeams.row.edit')"
      :disabled="busy"
      @click.stop="emit('edit')"
    >
      <Pencil class="size-3.5 text-z-link" />
    </ZIconButton>
    <RowActionMenu
      :label="t('fleetTeams.row.more', { name: team.displayName || team.name || '' })"
      menu-class="w-48 p-1.5"
      :disabled="busy"
    >
      <ZMenuItem @click.stop="emit('sync')">
        <template #icon>
          <RefreshCw class="size-3.5 text-z-text-quaternary" />
        </template>
        {{ t('fleetTeams.row.sync') }}
      </ZMenuItem>
      <ZMenuItem @click.stop="emit('check')">
        <template #icon>
          <Activity class="size-3.5 text-z-text-quaternary" />
        </template>
        {{ t('fleetTeams.row.check') }}
      </ZMenuItem>
      <ZMenuItem @click.stop="emit('refill')">
        <template #icon>
          <UserMinus class="size-3.5 text-z-warning" />
        </template>
        {{ t('fleetTeams.row.refill') }}
      </ZMenuItem>
      <ZMenuItem @click.stop="emit('fill')">
        <template #icon>
          <Sparkles class="size-3.5 text-z-text-quaternary" />
        </template>
        {{ t('fleetTeams.row.fill') }}
      </ZMenuItem>
      <ZMenuItem @click.stop="emit('recover')">
        <template #icon>
          <KeyRound class="size-3.5 text-z-text-quaternary" />
        </template>
        {{ t('fleetTeams.row.recover') }}
      </ZMenuItem>
      <ZMenuItem type="danger" @click.stop="emit('delete')">
        <template #icon>
          <Trash2 class="size-3.5" />
        </template>
        {{ t('fleetTeams.row.delete') }}
      </ZMenuItem>
    </RowActionMenu>
  </div>
</template>
