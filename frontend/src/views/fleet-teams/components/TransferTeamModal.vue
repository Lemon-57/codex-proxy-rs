<script setup lang="ts">
import type {
  FleetTeamTransferAccount,
  FleetTeamTransferCandidates,
  FleetTeamTransferTeam,
} from '@/api'

import { ZButton, ZConfirmDialog, ZDialog, ZEmpty, ZForm, ZFormItem, ZSelect, ZTag } from '@codex-proxy/ui'
import { AlertTriangle, ArrowRightLeft, LoaderCircle } from '@lucide/vue'
import { computed, shallowRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { fleetTeamGetTransferCandidates } from '@/api'
import { errorMessage } from '@/utils/operation'

const props = defineProps<{
  submitting: boolean
}>()

const emit = defineEmits<{
  submit: [motherId: string, childId: string]
}>()

const { t } = useI18n({ useScope: 'global' })
const open = defineModel<boolean>({ required: true })
const loading = shallowRef(false)
const error = shallowRef('')
const candidates = shallowRef<FleetTeamTransferCandidates>({ ok: true, teams: [], accounts: [] })
const motherId = shallowRef('')
const childId = shallowRef('')
const confirmOpen = shallowRef(false)

const teams = computed(() => candidates.value.teams.filter(team => team.accountId))
const accounts = computed(() => candidates.value.accounts)
const teamOptions = computed(() => teams.value.map(team => ({
  value: team.id,
  label: [
    team.name || team.email || team.id,
    team.email,
    seatsLabel(team),
    team.manageable
      ? ''
      : t('fleetTeams.transfer.credentialsPending'),
  ].filter(Boolean).join(' · '),
})))
const accountOptions = computed(() => accounts.value.map(account => ({
  value: account.id,
  label: [
    account.email,
    credentialLabel(account),
    account.plan,
  ].filter(Boolean).join(' · '),
})))
const selectedTeam = computed(() => teams.value.find(team => team.id === motherId.value) || null)
const selectedAccount = computed(() => accounts.value.find(account => account.id === childId.value) || null)
const canSubmit = computed(() => Boolean(motherId.value && childId.value))

function seatsLabel(team: FleetTeamTransferTeam) {
  if (team.used === null || team.used === undefined || team.seats === null || team.seats === undefined)
    return t('fleetTeams.transfer.seatsUnknown')
  return t('fleetTeams.transfer.seatsValue', { used: team.used, total: team.seats })
}

function credentialLabel(account: FleetTeamTransferAccount) {
  if (account.hasAccessToken)
    return t('fleetTeams.transfer.hasAccessToken')
  if (account.hasRefreshToken)
    return t('fleetTeams.transfer.hasRefreshToken')
  if (account.hasPassword && account.hasTotp)
    return t('fleetTeams.transfer.hasPassword')
  return t('fleetTeams.transfer.credentialUnknown')
}

async function loadCandidates() {
  if (loading.value)
    return
  loading.value = true
  error.value = ''
  try {
    const result = await fleetTeamGetTransferCandidates()
    candidates.value = result
    const nextTeams = result.teams.filter(team => team.accountId)
    motherId.value = nextTeams.find(team => team.manageable)?.id || nextTeams[0]?.id || ''
    childId.value = result.accounts[0]?.id || ''
  }
  catch (cause) {
    candidates.value = { ok: false, teams: [], accounts: [] }
    error.value = errorMessage(cause, t('fleetTeams.transfer.loadFailed'))
  }
  finally {
    loading.value = false
  }
}

function requestSubmit() {
  if (!canSubmit.value || props.submitting)
    return
  confirmOpen.value = true
}

function confirmSubmit() {
  if (!motherId.value || !childId.value)
    return
  confirmOpen.value = false
  emit('submit', motherId.value, childId.value)
}

watch(open, (value) => {
  if (value)
    void loadCandidates()
}, { immediate: true })
</script>

<template>
  <ZDialog
    v-model="open"
    destroy-on-close
    :title="t('fleetTeams.transfer.title')"
    :description="t('fleetTeams.transfer.description')"
    width="48rem"
    :show-close="!submitting"
    :close-on-click-modal="!submitting"
    :close-on-press-escape="!submitting"
  >
    <div v-if="loading" class="grid min-h-48 place-items-center">
      <div class="flex items-center gap-2.5 text-z-sm font-emphasis text-z-text-secondary" role="status">
        <LoaderCircle class="size-4 animate-spin motion-reduce:animate-none" />
        {{ t('fleetTeams.transfer.loading') }}
      </div>
    </div>

    <div v-else-if="error" class="grid gap-3">
      <p class="m-0 rounded-z bg-z-error-container px-3.5 py-3 text-z-sm text-z-error-on-container" role="alert">
        {{ error }}
      </p>
      <div>
        <ZButton @click="loadCandidates">
          {{ t('common.actions.refresh') }}
        </ZButton>
      </div>
    </div>

    <ZEmpty
      v-else-if="!teams.length || !accounts.length"
      :title="t('fleetTeams.transfer.emptyTitle')"
      :description="!teams.length
        ? t('fleetTeams.transfer.noTeams')
        : t('fleetTeams.transfer.noAccounts')"
    />

    <div v-else class="grid gap-5">
      <ZForm :model="{ motherId, childId }" @submit="requestSubmit">
        <ZFormItem :label="t('fleetTeams.transfer.sourceTeam')">
          <ZSelect
            v-model="motherId"
            :aria-label="t('fleetTeams.transfer.sourceTeam')"
            :options="teamOptions"
            :disabled="submitting"
            filterable
          />
        </ZFormItem>
        <ZFormItem :label="t('fleetTeams.transfer.targetAccount')">
          <ZSelect
            v-model="childId"
            :aria-label="t('fleetTeams.transfer.targetAccount')"
            :options="accountOptions"
            :disabled="submitting"
            filterable
          />
        </ZFormItem>
      </ZForm>

      <div class="grid items-center gap-3 rounded-z bg-z-fill-quaternary p-4 sm:grid-cols-[minmax(0,1fr)_auto_minmax(0,1fr)]">
        <div class="min-w-0">
          <span class="text-z-xs font-emphasis text-z-text-tertiary">{{ t('fleetTeams.transfer.from') }}</span>
          <strong class="mt-1 block truncate text-z text-z-text">{{ selectedTeam?.name || selectedTeam?.email || '—' }}</strong>
          <span class="mt-0.5 block truncate font-mono text-z-xs text-z-text-quaternary">{{ selectedTeam?.email || '—' }}</span>
        </div>
        <ArrowRightLeft class="size-4 justify-self-center text-z-text-tertiary" aria-hidden="true" />
        <div class="min-w-0">
          <span class="text-z-xs font-emphasis text-z-text-tertiary">{{ t('fleetTeams.transfer.to') }}</span>
          <strong class="mt-1 block truncate text-z text-z-text">{{ selectedAccount?.email || '—' }}</strong>
          <span class="mt-0.5 block truncate text-z-xs text-z-text-quaternary">
            {{ selectedAccount ? credentialLabel(selectedAccount) : '—' }}
          </span>
        </div>
      </div>

      <div class="flex items-start gap-2.5 rounded-z bg-z-warning-container px-3.5 py-3 text-z-sm text-z-warning-on-container">
        <AlertTriangle class="mt-0.5 size-4 shrink-0" aria-hidden="true" />
        <div class="grid gap-1">
          <strong>{{ t('fleetTeams.transfer.warningTitle') }}</strong>
          <span>{{ t('fleetTeams.transfer.warning') }}</span>
        </div>
      </div>

      <div class="flex flex-wrap items-center gap-2 text-z-xs text-z-text-tertiary">
        <ZTag>{{ t('fleetTeams.transfer.teamCount', { count: teams.length }) }}</ZTag>
        <ZTag>{{ t('fleetTeams.transfer.accountCount', { count: accounts.length }) }}</ZTag>
      </div>
    </div>

    <template #footer>
      <ZButton :disabled="submitting" @click="open = false">
        {{ t('common.actions.cancel') }}
      </ZButton>
      <ZButton
        type="danger"
        :loading="submitting"
        :disabled="loading || Boolean(error) || !canSubmit"
        @click="requestSubmit"
      >
        {{ t('fleetTeams.transfer.submit') }}
      </ZButton>
    </template>
  </ZDialog>

  <ZConfirmDialog
    v-model="confirmOpen"
    :title="t('fleetTeams.transfer.confirmTitle')"
    :description="t('fleetTeams.transfer.confirmDescription')"
    destructive
    :confirm-text="t('fleetTeams.transfer.confirmAction')"
    :loading="submitting"
    @confirm="confirmSubmit"
  >
    <p class="m-0">
      {{ t('fleetTeams.transfer.confirmBody', {
        team: selectedTeam?.name || selectedTeam?.email || '—',
        account: selectedAccount?.email || '—',
      }) }}
    </p>
    <p class="mt-3 mb-0 text-z-sm text-z-text-tertiary">
      {{ t('fleetTeams.transfer.confirmDetail') }}
    </p>
  </ZConfirmDialog>
</template>
