<script setup lang="ts">
import type { FormRules } from '@codex-proxy/ui'
import type {
  FleetTeamDiscoverPayload,
  FleetTeamDiscoverResult,
  FleetTeamJob,
  FleetTeamWorkspaceChoice,
} from '@/api'

import { ZButton, ZDialog, ZForm, ZFormItem, ZInput, ZSelect, ZTag } from '@codex-proxy/ui'
import { LoaderCircle } from '@lucide/vue'
import { computed, reactive, shallowRef, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'
import { notification as ZNotification } from '@/plugins/notification'
import { errorMessage } from '@/utils/operation'

interface DiscoverForm {
  name: string
  email: string
  password: string
  totp: string
  teamName: string
  accountId: string
  verificationCode: string
}

const props = defineProps<{
  submit: (payload: FleetTeamDiscoverPayload) => Promise<FleetTeamJob | null>
  job: FleetTeamJob | null
}>()

const emit = defineEmits<{
  saved: []
}>()

const { t } = useI18n({ useScope: 'global' })
const open = defineModel<boolean>({ required: true })
const formRef = useTemplateRef<InstanceType<typeof ZForm>>('formElement')
const form = reactive<DiscoverForm>(emptyForm())
const busy = shallowRef(false)
const error = shallowRef('')
const warning = shallowRef('')
const message = shallowRef('')
const setupId = shallowRef('')
const workspaces = shallowRef<FleetTeamWorkspaceChoice[]>([])
const selectedWorkspaceId = shallowRef('')
const phase = shallowRef<'form' | 'workspace' | 'verification'>('form')

const rules = computed<FormRules<DiscoverForm>>(() => ({
  email: {
    required: true,
    whitespace: true,
    type: 'email',
    trigger: ['blur', 'change'],
    message: t('fleetTeams.discover.emailRequired'),
  },
  password: {
    required: true,
    whitespace: true,
    trigger: ['blur', 'change'],
    message: t('fleetTeams.discover.passwordRequired'),
  },
  totp: {
    required: true,
    whitespace: true,
    trigger: ['blur', 'change'],
    message: t('fleetTeams.discover.totpRequired'),
  },
}))

const workspaceOptions = computed(() => workspaces.value.map(workspace => ({
  value: workspace.id,
  label: workspace.id,
})))
const showProgress = computed(() => busy.value || props.job?.status === 'queued' || props.job?.status === 'running')
const actionLabel = computed(() => {
  if (phase.value === 'workspace')
    return t('fleetTeams.discover.continue')
  if (phase.value === 'verification')
    return t('fleetTeams.discover.retryVerification')
  return t('fleetTeams.discover.submit')
})
const actionDisabled = computed(() => (
  busy.value
  || (phase.value === 'workspace' && !selectedWorkspaceId.value)
))

function emptyForm(): DiscoverForm {
  return {
    name: '',
    email: '',
    password: '',
    totp: '',
    teamName: '',
    accountId: '',
    verificationCode: '',
  }
}

function resetForm() {
  Object.assign(form, emptyForm())
  error.value = ''
  warning.value = ''
  message.value = ''
  setupId.value = ''
  workspaces.value = []
  selectedWorkspaceId.value = ''
  phase.value = 'form'
  formRef.value?.clearValidate()
}

function clearSecrets() {
  form.password = ''
  form.totp = ''
  form.verificationCode = ''
}

function discoverResult(job: FleetTeamJob) {
  if (!job.result || typeof job.result !== 'object')
    return null
  return job.result as FleetTeamDiscoverResult
}

function applyOutcome(job: FleetTeamJob) {
  const result = discoverResult(job)
  if (job.status === 'done' && !job.partial && result?.ok !== false) {
    if (result?.warning) {
      ZNotification.warning({ message: result.warning })
    }
    else {
      ZNotification.success({
        message: t('fleetTeams.feedback.teamDiscovered'),
      })
    }
    open.value = false
    emit('saved')
    return
  }

  const nextWorkspaces = Array.isArray(result?.workspaces)
    ? result.workspaces.filter(item => item?.id)
    : []
  if (nextWorkspaces.length > 0) {
    workspaces.value = nextWorkspaces
    setupId.value = String(result?.setupId || setupId.value)
    selectedWorkspaceId.value = nextWorkspaces.length === 1
      ? nextWorkspaces[0]?.id || ''
      : ''
    message.value = String(result?.message || '')
    phase.value = 'workspace'
    return
  }

  if (result?.needsInput || result?.phoneVerificationRequired) {
    setupId.value = String(result?.setupId || setupId.value)
    message.value = String(result?.message || '')
    phase.value = 'verification'
    return
  }

  if (job.partial) {
    const partialMessage = String(job.error || result?.message || t('fleetTeams.jobs.partial'))
    warning.value = partialMessage
    ZNotification.warning({ message: partialMessage })
    return
  }

  const failure = String(job.error || result?.message || t('fleetTeams.discover.failed'))
  error.value = failure
  ZNotification.error({ message: failure })
}

function submit() {
  if (actionDisabled.value)
    return
  void formRef.value?.validate().then(async (valid) => {
    if (!valid)
      return
    busy.value = true
    error.value = ''
    warning.value = ''
    message.value = ''
    try {
      const payload: FleetTeamDiscoverPayload = {
        email: form.email.trim(),
        name: form.name.trim() || undefined,
        password: form.password,
        totp: form.totp.trim(),
        teamName: form.teamName.trim() || undefined,
        accountId: form.accountId.trim() || undefined,
        ...(phase.value === 'workspace'
          ? { setupId: setupId.value, workspaceId: selectedWorkspaceId.value }
          : {}),
        ...(phase.value === 'verification'
          ? {
              setupId: setupId.value,
              verificationCode: form.verificationCode.trim(),
            }
          : {}),
      }
      const job = await props.submit(payload)
      if (!job) {
        error.value = t('fleetTeams.discover.failed')
        return
      }
      applyOutcome(job)
    }
    catch (cause) {
      error.value = errorMessage(cause, t('fleetTeams.discover.failed'))
    }
    finally {
      busy.value = false
    }
  }).catch(() => undefined)
}

watch(open, (value) => {
  if (value) {
    resetForm()
    return
  }
  clearSecrets()
}, { immediate: true })
</script>

<template>
  <ZDialog
    v-model="open"
    destroy-on-close
    :title="t('fleetTeams.discover.title')"
    :description="t('fleetTeams.discover.description')"
    width="46rem"
    :show-close="!busy"
    :close-on-click-modal="!busy"
    :close-on-press-escape="!busy"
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
      @submit="submit"
    >
      <div class="grid gap-4 sm:grid-cols-2">
        <ZFormItem :label="t('fleetTeams.discover.ownerName')">
          <ZInput
            v-model="form.name"
            :aria-label="t('fleetTeams.discover.ownerName')"
            :placeholder="t('fleetTeams.discover.ownerNamePlaceholder')"
            :disabled="busy"
          />
        </ZFormItem>
        <ZFormItem prop="email" :label="t('fleetTeams.discover.ownerEmail')" required>
          <ZInput
            v-model="form.email"
            type="email"
            :aria-label="t('fleetTeams.discover.ownerEmail')"
            :placeholder="t('fleetTeams.discover.ownerEmailPlaceholder')"
            :disabled="busy"
          />
        </ZFormItem>
        <ZFormItem prop="password" :label="t('fleetTeams.discover.password')" required>
          <ZInput
            v-model="form.password"
            type="password"
            :aria-label="t('fleetTeams.discover.password')"
            :placeholder="t('fleetTeams.discover.passwordPlaceholder')"
            :disabled="busy"
          />
        </ZFormItem>
        <ZFormItem prop="totp" :label="t('fleetTeams.discover.totp')" required>
          <ZInput
            v-model="form.totp"
            type="password"
            :aria-label="t('fleetTeams.discover.totp')"
            :placeholder="t('fleetTeams.discover.totpPlaceholder')"
            :disabled="busy"
          />
        </ZFormItem>
        <ZFormItem :label="t('fleetTeams.discover.teamName')">
          <ZInput
            v-model="form.teamName"
            :aria-label="t('fleetTeams.discover.teamName')"
            :placeholder="t('fleetTeams.discover.teamNamePlaceholder')"
            :disabled="busy"
          />
        </ZFormItem>
        <ZFormItem :label="t('fleetTeams.discover.teamId')">
          <ZInput
            v-model="form.accountId"
            :aria-label="t('fleetTeams.discover.teamId')"
            :placeholder="t('fleetTeams.discover.teamIdPlaceholder')"
            :disabled="busy"
          />
        </ZFormItem>
      </div>

      <div
        v-if="phase === 'workspace'"
        class="grid gap-3 rounded-z border border-z-border bg-z-fill-quaternary p-4"
      >
        <div class="flex flex-wrap items-center gap-2">
          <ZTag type="info">
            {{ t('fleetTeams.discover.workspaceRequired') }}
          </ZTag>
          <span v-if="message" class="text-z-sm text-z-text-secondary">{{ message }}</span>
        </div>
        <ZFormItem :label="t('fleetTeams.discover.workspace')">
          <ZSelect
            v-model="selectedWorkspaceId"
            :aria-label="t('fleetTeams.discover.workspace')"
            :options="workspaceOptions"
            :disabled="busy"
            :placeholder="t('fleetTeams.discover.selectWorkspace')"
          />
        </ZFormItem>
      </div>

      <div
        v-if="phase === 'verification'"
        class="grid gap-3 rounded-z border border-z-border bg-z-warning-container/40 p-4"
      >
        <div class="flex flex-wrap items-center gap-2">
          <ZTag type="warning">
            {{ t('fleetTeams.discover.verificationRequired') }}
          </ZTag>
          <span class="text-z-sm text-z-text-secondary">
            {{ message || t('fleetTeams.discover.verificationHint') }}
          </span>
        </div>
        <ZFormItem :label="t('fleetTeams.discover.verificationCode')">
          <ZInput
            v-model="form.verificationCode"
            autocomplete="one-time-code"
            :aria-label="t('fleetTeams.discover.verificationCode')"
            :placeholder="t('fleetTeams.discover.verificationPlaceholder')"
            :disabled="busy"
          />
        </ZFormItem>
      </div>

      <div
        v-if="showProgress"
        class="flex items-center gap-3 rounded-z bg-z-info-container px-3.5 py-3 text-z-sm text-z-info-on-container"
        role="status"
        aria-live="polite"
      >
        <LoaderCircle class="size-4 shrink-0 animate-spin motion-reduce:animate-none" />
        <span class="min-w-0 flex-1">
          {{ job?.progress?.message || t('fleetTeams.discover.waiting') }}
        </span>
        <span v-if="job?.progress?.total" class="font-mono text-z-xs tabular-nums">
          {{ job.progress.done ?? 0 }} / {{ job.progress.total }}
        </span>
      </div>

      <p
        v-if="error"
        class="m-0 wrap-break-word rounded-z bg-z-error-container px-3.5 py-3 text-z-sm text-z-error-on-container"
        role="alert"
      >
        {{ error }}
      </p>
      <p
        v-if="warning"
        class="m-0 wrap-break-word rounded-z bg-z-warning-container px-3.5 py-3 text-z-sm text-z-warning-on-container"
        role="status"
      >
        {{ warning }}
      </p>
    </ZForm>

    <template #footer>
      <ZButton :disabled="busy" @click="open = false">
        {{ t('common.actions.cancel') }}
      </ZButton>
      <ZButton type="primary" :loading="busy" :disabled="actionDisabled" @click="submit">
        {{ actionLabel }}
      </ZButton>
    </template>
  </ZDialog>
</template>
