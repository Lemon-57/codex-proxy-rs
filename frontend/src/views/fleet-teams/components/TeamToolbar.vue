<script setup lang="ts">
import type { FleetTeamStatusKind } from '../utils/teams'

import { ZButton, ZDropdown, ZInput, ZMenuItem, ZSelect } from '@codex-proxy/ui'
import { ArrowRightLeft, ChevronDown, CloudSync, KeyRound, Plus, RefreshCw, Search, Sparkles, UserMinus } from '@lucide/vue'
import { useI18n } from 'vue-i18n'

defineProps<{
  statusOptions: Array<{ label: string, value: 'all' | FleetTeamStatusKind }>
  busy: boolean
}>()

const emit = defineEmits<{
  checkAll: []
  syncGateway: []
  refillAll: []
  fillAll: []
  transfer: []
  discover: []
  manual: []
}>()

const { t } = useI18n({ useScope: 'global' })

const search = defineModel<string>('search', { required: true })
const status = defineModel<'all' | FleetTeamStatusKind>('status', { required: true })
</script>

<template>
  <div class="flex w-full flex-col gap-3 sm:flex-row sm:flex-wrap sm:items-center">
    <div class="flex min-w-0 flex-col gap-3 sm:max-w-127 sm:flex-[1_1_24rem] sm:flex-row sm:items-center">
      <ZInput
        v-model="search"
        class="min-w-0 sm:flex-1"
        :aria-label="t('fleetTeams.filters.searchLabel')"
        :placeholder="t('fleetTeams.filters.searchPlaceholder')"
      >
        <template #prefix>
          <Search class="size-4.5 text-z-text-tertiary" />
        </template>
      </ZInput>
      <ZSelect
        v-model="status"
        class="w-full sm:w-44"
        :aria-label="t('fleetTeams.filters.statusLabel')"
        :options="statusOptions"
      />
    </div>

    <div class="flex flex-wrap items-center justify-end gap-2 sm:ml-auto">
      <ZButton variant="plain" :disabled="busy" @click="emit('checkAll')">
        <template #icon>
          <RefreshCw class="size-4" />
        </template>
        {{ t('fleetTeams.toolbar.checkAll') }}
      </ZButton>
      <ZButton variant="plain" :disabled="busy" @click="emit('syncGateway')">
        <template #icon>
          <CloudSync class="size-4" />
        </template>
        {{ t('fleetTeams.toolbar.syncGateway') }}
      </ZButton>
      <ZButton type="danger" variant="plain" :disabled="busy" @click="emit('refillAll')">
        <template #icon>
          <UserMinus class="size-4" />
        </template>
        {{ t('fleetTeams.toolbar.refillAll') }}
      </ZButton>
      <ZButton :disabled="busy" @click="emit('fillAll')">
        <template #icon>
          <Sparkles class="size-4" />
        </template>
        {{ t('fleetTeams.toolbar.fillAll') }}
      </ZButton>
      <ZButton :disabled="busy" @click="emit('transfer')">
        <template #icon>
          <ArrowRightLeft class="size-4" />
        </template>
        {{ t('fleetTeams.toolbar.transfer') }}
      </ZButton>
      <ZDropdown menu-class="w-48 p-1.5">
        <template #reference="{ trigger }">
          <ZButton type="primary" v-bind="trigger" :disabled="busy">
            <template #icon>
              <Plus class="size-4" />
            </template>
            {{ t('fleetTeams.toolbar.addTeam') }}
            <ChevronDown class="size-3.5" />
          </ZButton>
        </template>
        <ZMenuItem @click="emit('discover')">
          <template #icon>
            <KeyRound class="size-3.5 text-z-text-quaternary" />
          </template>
          {{ t('fleetTeams.toolbar.addByDiscover') }}
        </ZMenuItem>
        <ZMenuItem @click="emit('manual')">
          <template #icon>
            <Plus class="size-3.5 text-z-text-quaternary" />
          </template>
          {{ t('fleetTeams.toolbar.addManually') }}
        </ZMenuItem>
      </ZDropdown>
    </div>
  </div>
</template>
