<script setup lang="ts">
import type { SelectOption } from '@codex-proxy/ui'
import { ZButton, ZInput, ZSelect } from '@codex-proxy/ui'
import { Search, Upload } from '@lucide/vue'
import { useI18n } from 'vue-i18n'

defineProps<{
  accountStatusOptions: SelectOption<string>[]
  authPlaceholder: string
  authStatusOptions: SelectOption<string>[]
  busy: boolean
  planOptions: SelectOption<string>[]
  supplierOptions: SelectOption<string>[]
}>()

const emit = defineEmits<{
  import: []
}>()

const { t } = useI18n({ useScope: 'global' })

const search = defineModel<string>('search', { required: true })
const plan = defineModel<string>('plan', { required: true })
const accountFilter = defineModel<string>('accountFilter', { required: true })
const authSelection = defineModel<string>('authSelection', { required: true })
const supplier = defineModel<string>('supplier', { required: true })
</script>

<template>
  <div
    class="flex w-full flex-col gap-3 lg:flex-row lg:flex-wrap lg:items-center"
    role="group"
    :aria-label="t('fleetReauth.filters.label')"
  >
    <div class="grid min-w-0 flex-1 grid-cols-1 gap-2 sm:grid-cols-2 xl:flex xl:flex-wrap xl:gap-3">
      <ZInput
        v-model="search"
        class="min-w-0 sm:col-span-2 xl:w-72 xl:flex-none"
        clearable
        :aria-label="t('fleetReauth.filters.searchAria')"
        :placeholder="t('fleetReauth.filters.search')"
      >
        <template #prefix>
          <Search class="size-4.5 text-z-text-tertiary" />
        </template>
      </ZInput>

      <ZSelect
        v-model="plan"
        :options="planOptions"
        :aria-label="t('fleetReauth.filters.planAria')"
        class="min-w-0 xl:w-36 xl:flex-none"
      />
      <ZSelect
        v-model="accountFilter"
        :options="accountStatusOptions"
        :aria-label="t('fleetReauth.filters.accountStatusAria')"
        class="min-w-0 xl:w-40 xl:flex-none"
      />
      <ZSelect
        v-model="authSelection"
        :options="authStatusOptions"
        :placeholder="authPlaceholder"
        :aria-label="t('fleetReauth.filters.authStatusAria')"
        class="min-w-0 xl:w-44 xl:flex-none"
      />
      <ZSelect
        v-model="supplier"
        :options="supplierOptions"
        filterable
        :aria-label="t('fleetReauth.filters.supplierAria')"
        class="min-w-0 xl:w-40 xl:flex-none"
      />
    </div>

    <div class="flex shrink-0 flex-wrap items-center justify-end gap-2">
      <slot name="actions" />
      <ZButton
        type="primary"
        :disabled="busy"
        @click="emit('import')"
      >
        <template #icon>
          <Upload class="size-4" />
        </template>
        {{ t('fleetReauth.actions.import') }}
      </ZButton>
    </div>
  </div>
</template>
