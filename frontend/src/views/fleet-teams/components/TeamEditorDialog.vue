<script setup lang="ts">
import type { FormRules } from '@codex-proxy/ui'
import type {
  FleetTeamInviteSeatType,
  FleetTeamMother,
  FleetTeamMotherCreatePayload,
  FleetTeamMotherUpdatePayload,
  FleetTeamRotationMode,
} from '@/api'

import { ZButton, ZDialog, ZForm, ZFormItem, ZInput, ZInputNumber, ZSegmented, ZSelect, ZSwitch } from '@codex-proxy/ui'
import { computed, reactive, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { fleetTeamInviteSeatTypeOptions, fleetTeamRotationModeOptions } from '../constants'

interface TeamEditorForm {
  name: string
  email: string
  password: string
  totp: string
  accessToken: string
  teamName: string
  accountId: string
  rotationMode: FleetTeamRotationMode
  rotationEnabled: boolean
  dailyRotationLimit: number
  inviteSeatType: FleetTeamInviteSeatType
}

const props = defineProps<{
  mode: 'create' | 'edit'
  mother: FleetTeamMother | null
  saving: boolean
}>()

const emit = defineEmits<{
  save: [payload: FleetTeamMotherCreatePayload | FleetTeamMotherUpdatePayload]
}>()

const { t } = useI18n({ useScope: 'global' })
const open = defineModel<boolean>({ required: true })
const formRef = useTemplateRef<InstanceType<typeof ZForm>>('formElement')
const form = reactive<TeamEditorForm>(emptyForm())

const title = computed(() => props.mode === 'create'
  ? t('fleetTeams.editor.createTitle')
  : t('fleetTeams.editor.editTitle'))
const description = computed(() => props.mode === 'create'
  ? t('fleetTeams.editor.createDescription')
  : t('fleetTeams.editor.editDescription'))
const rules = computed<FormRules<TeamEditorForm>>(() => ({
  email: {
    required: true,
    whitespace: true,
    type: 'email',
    trigger: ['blur', 'change'],
    message: t('fleetTeams.editor.emailRequired'),
  },
  accountId: {
    required: props.mode === 'create',
    whitespace: true,
    trigger: ['blur', 'change'],
    message: t('fleetTeams.editor.teamIdRequired'),
  },
  dailyRotationLimit: {
    type: 'number',
    min: 1,
    max: 100,
    trigger: 'change',
    message: t('fleetTeams.editor.dailyLimitInvalid'),
  },
}))

function emptyForm(): TeamEditorForm {
  return {
    name: '',
    email: '',
    password: '',
    totp: '',
    accessToken: '',
    teamName: '',
    accountId: '',
    rotationMode: 'fixed',
    rotationEnabled: true,
    dailyRotationLimit: 3,
    inviteSeatType: 'auto',
  }
}

function normalizeInviteSeatType(value: string | null | undefined): FleetTeamInviteSeatType {
  return ['default', 'prolite', 'usage_based'].includes(String(value))
    ? value as FleetTeamInviteSeatType
    : 'auto'
}

function resetForm() {
  const mother = props.mother
  form.name = String(mother?.name || '')
  form.email = String(mother?.email || '')
  form.password = ''
  form.totp = ''
  form.accessToken = ''
  form.teamName = String(mother?.teamName || mother?.displayName || '')
  const motherTeam = String(mother?.team || '')
  form.accountId = String(mother?.accountId || (motherTeam !== mother?.id
    ? motherTeam
    : ''))
  form.rotationMode = mother?.rotationMode === 'rotating'
    ? 'rotating'
    : 'fixed'
  form.rotationEnabled = mother?.rotationEnabled !== false
  form.dailyRotationLimit = Math.min(100, Math.max(1, Number(mother?.dailyRotationLimit) || 3))
  form.inviteSeatType = normalizeInviteSeatType(mother?.inviteSeatType)
  formRef.value?.clearValidate()
}

function clearSecrets() {
  form.password = ''
  form.totp = ''
  form.accessToken = ''
}

function requestSave() {
  if (props.saving)
    return
  void formRef.value?.validate().then((valid) => {
    if (!valid)
      return
    const email = form.email.trim()
    const common = {
      email,
      name: form.name.trim(),
      teamName: form.teamName.trim(),
      rotationMode: form.rotationMode,
      rotationEnabled: form.rotationEnabled,
      inviteSeatType: form.inviteSeatType,
      dailyRotationLimit: Math.min(100, Math.max(1, form.dailyRotationLimit)),
      ...(form.password
        ? { password: form.password }
        : {}),
      ...(form.totp.trim()
        ? {
            totp: form.totp.trim(),
          }
        : {}),
      ...(form.accessToken.trim()
        ? {
            accessToken: form.accessToken.trim(),
          }
        : {}),
    }
    if (props.mode === 'create') {
      const accountId = form.accountId.trim()
      emit('save', {
        ...common,
        accountId,
        team: accountId,
        primaryOwnerEmail: email,
      })
      return
    }
    emit('save', common)
  }).catch(() => undefined)
}

watch(open, (value) => {
  if (value)
    resetForm()
  else
    clearSecrets()
}, { immediate: true })
</script>

<template>
  <ZDialog
    v-model="open"
    destroy-on-close
    :title="title"
    :description="description"
    width="48rem"
    :show-close="!saving"
    :close-on-click-modal="!saving"
    :close-on-press-escape="!saving"
    @open="resetForm"
  >
    <ZForm
      ref="formElement"
      :model="form"
      :rules="rules"
      :validate-on-rule-change="false"
      scroll-to-error
      focus-on-error
      novalidate
      @submit="requestSave"
    >
      <div class="grid gap-4 sm:grid-cols-2">
        <ZFormItem :label="t('fleetTeams.editor.ownerName')">
          <ZInput
            v-model="form.name"
            :aria-label="t('fleetTeams.editor.ownerName')"
            :placeholder="t('fleetTeams.editor.ownerNamePlaceholder')"
            :disabled="saving"
          />
        </ZFormItem>
        <ZFormItem prop="email" :label="t('fleetTeams.editor.ownerEmail')" required>
          <ZInput
            v-model="form.email"
            type="email"
            :aria-label="t('fleetTeams.editor.ownerEmail')"
            :placeholder="t('fleetTeams.editor.ownerEmailPlaceholder')"
            :disabled="saving"
          />
        </ZFormItem>
        <ZFormItem :label="t('fleetTeams.editor.teamName')">
          <ZInput
            v-model="form.teamName"
            :aria-label="t('fleetTeams.editor.teamName')"
            :placeholder="t('fleetTeams.editor.teamNamePlaceholder')"
            :disabled="saving"
          />
        </ZFormItem>
        <ZFormItem prop="accountId" :label="t('fleetTeams.editor.teamId')" :required="mode === 'create'">
          <ZInput
            v-model="form.accountId"
            :aria-label="t('fleetTeams.editor.teamId')"
            :placeholder="t('fleetTeams.editor.teamIdPlaceholder')"
            :disabled="saving || mode === 'edit'"
          />
        </ZFormItem>
      </div>

      <div class="grid gap-1">
        <h3 class="m-0 text-z-sm font-heavy text-z-text">
          {{ t('fleetTeams.editor.credentials') }}
        </h3>
        <p class="m-0 text-z-xs text-z-text-tertiary">
          {{ t('fleetTeams.editor.credentialsHint') }}
        </p>
      </div>
      <div class="grid gap-4 sm:grid-cols-2">
        <ZFormItem :label="t('fleetTeams.editor.password')">
          <ZInput
            v-model="form.password"
            type="password"
            :aria-label="t('fleetTeams.editor.password')"
            :placeholder="mother?.credentialsStatus?.hasPassword
              ? t('fleetTeams.editor.savedPasswordHint')
              : t('fleetTeams.editor.passwordPlaceholder')"
            :disabled="saving"
          />
        </ZFormItem>
        <ZFormItem :label="t('fleetTeams.editor.totp')">
          <ZInput
            v-model="form.totp"
            type="password"
            :aria-label="t('fleetTeams.editor.totp')"
            :placeholder="mother?.credentialsStatus?.hasTotp
              ? t('fleetTeams.editor.savedTotpHint')
              : t('fleetTeams.editor.totpPlaceholder')"
            :disabled="saving"
          />
        </ZFormItem>
        <ZFormItem class="sm:col-span-2" :label="t('fleetTeams.editor.accessToken')">
          <ZInput
            v-model="form.accessToken"
            type="password"
            :aria-label="t('fleetTeams.editor.accessToken')"
            :placeholder="mother?.credentialsStatus?.hasAccessToken
              ? t('fleetTeams.editor.savedAccessTokenHint')
              : t('fleetTeams.editor.accessTokenPlaceholder')"
            :disabled="saving"
          />
        </ZFormItem>
      </div>

      <div class="grid gap-1">
        <h3 class="m-0 text-z-sm font-heavy text-z-text">
          {{ t('fleetTeams.editor.policy') }}
        </h3>
      </div>
      <div class="grid gap-4 sm:grid-cols-2">
        <ZFormItem :label="t('fleetTeams.editor.rotationMode')">
          <ZSegmented
            v-model="form.rotationMode"
            :aria-label="t('fleetTeams.editor.rotationMode')"
            :options="fleetTeamRotationModeOptions"
            :disabled="saving"
          />
        </ZFormItem>
        <ZFormItem :label="t('fleetTeams.editor.inviteSeatType')">
          <ZSelect
            v-model="form.inviteSeatType"
            :aria-label="t('fleetTeams.editor.inviteSeatType')"
            :options="fleetTeamInviteSeatTypeOptions"
            :disabled="saving"
          />
        </ZFormItem>
        <ZFormItem prop="dailyRotationLimit" :label="t('fleetTeams.editor.dailyRotationLimit')">
          <ZInputNumber
            v-model="form.dailyRotationLimit"
            :aria-label="t('fleetTeams.editor.dailyRotationLimit')"
            :min="1"
            :max="100"
            :disabled="saving"
          />
        </ZFormItem>
        <ZFormItem :label="t('fleetTeams.editor.autoMaintenance')">
          <div class="flex min-h-11 items-center gap-3">
            <ZSwitch
              v-model="form.rotationEnabled"
              :aria-label="t('fleetTeams.editor.autoMaintenance')"
              :disabled="saving"
            />
            <span class="text-z-sm text-z-text-secondary">
              {{ form.rotationEnabled
                ? t('fleetTeams.editor.autoMaintenanceOn')
                : t('fleetTeams.editor.autoMaintenanceOff') }}
            </span>
          </div>
        </ZFormItem>
      </div>
    </ZForm>

    <template #footer>
      <ZButton :disabled="saving" @click="open = false">
        {{ t('common.actions.cancel') }}
      </ZButton>
      <ZButton type="primary" :loading="saving" @click="requestSave">
        {{ t('common.actions.save') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
