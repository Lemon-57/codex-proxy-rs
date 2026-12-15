<script setup lang="ts">
import type { ReauthSettingsForm } from './types'
import type {
  FleetSettingsActivation,
  FleetSettingsTeamSettings,
} from '@/api'
import { ZButton, ZConfirmDialog, ZPageHeader, ZSegmented } from '@codex-proxy/ui'
import { RefreshCw } from '@lucide/vue'
import { computed, onMounted, shallowRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import GatewayGroupsCard from './components/GatewayGroupsCard.vue'
import HistoryCard from './components/HistoryCard.vue'
import ReauthSettingsCard from './components/ReauthSettingsCard.vue'
import TeamSettingsCard from './components/TeamSettingsCard.vue'
import { useFleetSettings } from './composables/useFleetSettings'

type SettingsSection = 'team' | 'gateway' | 'reauth' | 'history'
type ActivationField = keyof FleetSettingsActivation

interface PendingActivation {
  field: ActivationField
  enabled: boolean
}

const { t } = useI18n({ useScope: 'global' })
const section = shallowRef<SettingsSection>('team')
const sectionOptions = computed(() => [
  {
    label: t('fleetSettings.tabs.team'),
    value: 'team',
  },
  {
    label: t('fleetSettings.tabs.gateway'),
    value: 'gateway',
  },
  {
    label: t('fleetSettings.tabs.reauth'),
    value: 'reauth',
  },
  {
    label: t('fleetSettings.tabs.history'),
    value: 'history',
  },
])

const {
  teamLoading,
  teamError,
  configLoading,
  configError,
  statusLoading,
  statusError,
  activationLoading,
  activationError,
  historyLoading,
  historyError,
  gatewayGroupsLoading,
  gatewayGroupsError,
  gatewayError,
  gatewayState,
  gatewayGroups,
  gatewayGroupsLoaded,
  gatewayGroupConflict,
  reauthConfig,
  runtimeStatus,
  activation,
  history,
  historyTotal,
  historyPage,
  historyPageSize,
  teamForm,
  gatewayForm,
  reauthForm,
  teamDirty,
  gatewayDirty,
  reauthDirty,
  initialLoading,
  savingTeam,
  savingGateway,
  savingReauth,
  savingActivation,
  migrateJob,
  migrateStarting,
  migrateCancelling,
  migrateError,
  loadAll,
  loadHistory,
  changeHistoryPage,
  changeHistoryPageSize,
  loadGatewayGroups,
  saveTeamSettings,
  saveGatewaySettings,
  startLegacyMigration,
  cancelLegacyMigration,
  saveReauthSettings,
  saveActivation,
} = useFleetSettings()

const pendingActivation = shallowRef<PendingActivation | null>(null)
const activationConfirmOpen = shallowRef(false)

const teamModel = computed({
  get: () => teamForm,
  set: value => Object.assign(teamForm, value),
})
const gatewayModel = computed({
  get: () => gatewayForm,
  set: value => Object.assign(gatewayForm, value),
})
const reauthModel = computed({
  get: () => reauthForm,
  set: value => Object.assign(reauthForm, value),
})

const teamDisabled = computed(() => teamLoading.value || savingTeam.value)
const gatewayDisabled = computed(() => teamLoading.value || savingGateway.value)
const reauthDisabled = computed(() => (
  configLoading.value || statusLoading.value || savingReauth.value
))
const activationAvailable = computed(() => (
  activation.value !== null && !activationLoading.value
))
const activationTarget = computed(() => {
  if (pendingActivation.value?.field === 'reauth')
    return t('fleetSettings.activation.reauthName')
  if (pendingActivation.value?.field === 'team')
    return t('fleetSettings.activation.teamName')
  return ''
})
const activationConfirmTitle = computed(() => {
  if (!pendingActivation.value)
    return ''
  return pendingActivation.value.enabled
    ? t('fleetSettings.activation.confirmEnableTitle', { name: activationTarget.value })
    : t('fleetSettings.activation.confirmDisableTitle', { name: activationTarget.value })
})
const activationConfirmDescription = computed(() => {
  const pending = pendingActivation.value
  if (!pending)
    return ''
  if (pending.field === 'reauth') {
    return pending.enabled
      ? t('fleetSettings.activation.reauthEnableDescription')
      : t('fleetSettings.activation.reauthDisableDescription')
  }
  return pending.enabled
    ? t('fleetSettings.activation.teamEnableDescription')
    : t('fleetSettings.activation.teamDisableDescription')
})
const activationConfirmText = computed(() => (
  pendingActivation.value?.enabled
    ? t('fleetSettings.activation.enable')
    : t('fleetSettings.activation.disable')
))

watch(section, (value) => {
  if (value === 'gateway' && !gatewayGroupsLoaded.value && !gatewayGroupsLoading.value)
    void loadGatewayGroups(true)
  if (value === 'history' && historyError.value && !historyLoading.value)
    void loadHistory()
})
watch(activationConfirmOpen, (open) => {
  if (!open)
    pendingActivation.value = null
})

onMounted(() => {
  void loadAll()
})

function setSection(value: string) {
  if (value === 'team' || value === 'gateway' || value === 'reauth' || value === 'history')
    section.value = value
}

async function refreshAll() {
  await loadAll()
  if (gatewayGroupsLoaded.value)
    await loadGatewayGroups(true)
}

function setTeamModel(value: FleetSettingsTeamSettings) {
  teamModel.value = value
}

function setReauthModel(value: ReauthSettingsForm) {
  reauthModel.value = value
}

function requestActivationChange(field: ActivationField, enabled: boolean) {
  if (!activation.value)
    return
  pendingActivation.value = { field, enabled }
  activationConfirmOpen.value = true
}

async function confirmActivationChange() {
  const pending = pendingActivation.value
  const current = activation.value
  if (!pending || !current)
    return
  const next: FleetSettingsActivation = pending.field === 'reauth'
    ? { reauth: pending.enabled, team: current.team }
    : { reauth: current.reauth, team: pending.enabled }
  if (await saveActivation(next)) {
    activationConfirmOpen.value = false
    pendingActivation.value = null
  }
}
</script>

<template>
  <div class="flex h-page min-h-min! w-full flex-none! flex-col">
    <ZPageHeader
      :title="t('fleetSettings.title')"
      :description="t('fleetSettings.description')"
    >
      <template #actions>
        <ZButton variant="plain" :disabled="initialLoading" @click="refreshAll">
          <template #icon>
            <RefreshCw
              class="size-4"
              :class="{ 'animate-spin motion-reduce:animate-none': initialLoading }"
            />
          </template>
          {{ t('common.actions.refresh') }}
        </ZButton>
      </template>
    </ZPageHeader>

    <div class="mt-5 flex shrink-0 flex-wrap items-center gap-3">
      <ZSegmented
        :model-value="section"
        :options="sectionOptions"
        :aria-label="t('fleetSettings.tabs.label')"
        class="w-full sm:w-auto"
        @update:model-value="setSection"
      />
      <span
        v-if="teamDirty || gatewayDirty || reauthDirty"
        class="inline-flex items-center gap-1.5 text-z-xs text-z-warning-text"
      >
        <span class="size-1.5 rounded-full bg-z-warning" aria-hidden="true" />
        {{ t('fleetSettings.unsavedChanges') }}
      </span>
    </div>

    <div class="mt-5 min-h-0 flex-1 overflow-y-auto">
      <TeamSettingsCard
        v-if="section === 'team'"
        :settings="teamModel"
        :saving="savingTeam"
        :dirty="teamDirty"
        :disabled="teamDisabled"
        :error="teamError"
        :activation="activation?.team ?? false"
        :activation-available="activationAvailable"
        :activation-saving="savingActivation"
        :activation-error="activationError"
        @update:settings="setTeamModel"
        @save="saveTeamSettings"
        @toggle-activation="requestActivationChange('team', $event)"
      />

      <GatewayGroupsCard
        v-else-if="section === 'gateway'"
        v-model:settings="gatewayModel"
        :overview="gatewayGroups"
        :groups-loading="gatewayGroupsLoading"
        :groups-error="gatewayGroupsError"
        :state="gatewayState"
        :saving="savingGateway"
        :dirty="gatewayDirty"
        :disabled="gatewayDisabled"
        :error="gatewayError || teamError"
        :conflict="gatewayGroupConflict"
        :migrate-job="migrateJob"
        :migrate-starting="migrateStarting"
        :migrate-cancelling="migrateCancelling"
        :migrate-error="migrateError"
        @save="saveGatewaySettings"
        @refresh-groups="loadGatewayGroups(false)"
        @migrate="startLegacyMigration"
        @cancel-migration="cancelLegacyMigration"
      />

      <ReauthSettingsCard
        v-else-if="section === 'reauth'"
        :form="reauthModel"
        :config="reauthConfig"
        :status="runtimeStatus"
        :saving="savingReauth"
        :dirty="reauthDirty"
        :disabled="reauthDisabled"
        :error="configError"
        :status-error="statusError"
        :activation="activation?.reauth ?? false"
        :activation-available="activationAvailable"
        :activation-saving="savingActivation"
        :activation-error="activationError"
        @update:form="setReauthModel"
        @save="saveReauthSettings"
        @toggle-activation="requestActivationChange('reauth', $event)"
      />

      <div v-else class="flex h-full min-h-125 flex-col">
        <HistoryCard
          v-model:page="historyPage"
          v-model:page-size="historyPageSize"
          :items="history"
          :total="historyTotal"
          :loading="historyLoading"
          :error="historyError"
          @refresh="loadHistory()"
          @page-change="changeHistoryPage"
          @page-size-change="changeHistoryPageSize"
        />
      </div>
    </div>

    <ZConfirmDialog
      v-model="activationConfirmOpen"
      :title="activationConfirmTitle"
      :description="activationConfirmDescription"
      :confirm-text="activationConfirmText"
      :confirm-disabled="!pendingActivation"
      :loading="savingActivation"
      @confirm="confirmActivationChange"
    />
  </div>
</template>
