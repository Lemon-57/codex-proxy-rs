<script setup lang="ts">
import type { FormRules } from '@codex-proxy/ui'
import type { FleetTeamMother, FleetTeamMotherRecoverPayload } from '@/api'

import { ZButton, ZDialog, ZForm, ZFormItem, ZInput } from '@codex-proxy/ui'
import { computed, reactive, useTemplateRef, watch } from 'vue'
import { useI18n } from 'vue-i18n'

interface RecoverForm {
  email: string
  password: string
  totp: string
}

const props = defineProps<{
  mother: FleetTeamMother | null
  saving: boolean
}>()

const emit = defineEmits<{
  submit: [payload: FleetTeamMotherRecoverPayload]
}>()

const { t } = useI18n({ useScope: 'global' })
const open = defineModel<boolean>({ required: true })
const formRef = useTemplateRef<InstanceType<typeof ZForm>>('formElement')
const form = reactive<RecoverForm>({
  email: '',
  password: '',
  totp: '',
})
const rules = computed<FormRules<RecoverForm>>(() => ({
  email: {
    required: true,
    whitespace: true,
    type: 'email',
    trigger: ['blur', 'change'],
    message: t('fleetTeams.recover.emailRequired'),
  },
}))

function resetForm() {
  form.email = String(props.mother?.email || '')
  form.password = ''
  form.totp = ''
  formRef.value?.clearValidate()
}

function clearSecrets() {
  form.password = ''
  form.totp = ''
}

function submit() {
  if (props.saving)
    return
  void formRef.value?.validate().then((valid) => {
    if (!valid)
      return
    emit('submit', {
      email: form.email.trim(),
      ...(form.password
        ? { password: form.password }
        : {}),
      ...(form.totp.trim()
        ? {
            totp: form.totp.trim(),
          }
        : {}),
    })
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
    :title="t('fleetTeams.recover.title')"
    :description="t('fleetTeams.recover.description')"
    width="40rem"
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
      @submit="submit"
    >
      <div class="grid gap-4 sm:grid-cols-2">
        <ZFormItem prop="email" :label="t('fleetTeams.recover.email')" required>
          <ZInput
            v-model="form.email"
            type="email"
            :aria-label="t('fleetTeams.recover.email')"
            :disabled="saving"
          />
        </ZFormItem>
        <ZFormItem :label="t('fleetTeams.recover.password')">
          <ZInput
            v-model="form.password"
            type="password"
            :aria-label="t('fleetTeams.recover.password')"
            :placeholder="mother?.credentialsStatus?.hasPassword
              ? t('fleetTeams.recover.savedPasswordHint')
              : t('fleetTeams.recover.passwordPlaceholder')"
            :disabled="saving"
          />
        </ZFormItem>
        <ZFormItem :label="t('fleetTeams.recover.totp')">
          <ZInput
            v-model="form.totp"
            type="password"
            :aria-label="t('fleetTeams.recover.totp')"
            :placeholder="mother?.credentialsStatus?.hasTotp
              ? t('fleetTeams.recover.savedTotpHint')
              : t('fleetTeams.recover.totpPlaceholder')"
            :disabled="saving"
          />
        </ZFormItem>
      </div>
      <p class="m-0 text-z-xs text-z-text-tertiary">
        {{ t('fleetTeams.recover.hint') }}
      </p>
    </ZForm>

    <template #footer>
      <ZButton :disabled="saving" @click="open = false">
        {{ t('common.actions.cancel') }}
      </ZButton>
      <ZButton type="primary" :loading="saving" @click="submit">
        {{ t('fleetTeams.recover.submit') }}
      </ZButton>
    </template>
  </ZDialog>
</template>
