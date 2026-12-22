<script setup lang="ts">
import type { FleetReauthAccountGroup } from '@/api'
import { ZPopover, ZTag } from '@codex-proxy/ui'
import { useMediaQuery } from '@vueuse/core'
import { useI18n } from 'vue-i18n'

defineProps<{
  groups: FleetReauthAccountGroup[]
}>()

const { t } = useI18n({ useScope: 'global' })
const canHover = useMediaQuery('(hover: hover)')
</script>

<template>
  <div v-if="groups.length" class="flex min-w-0 items-center gap-1">
    <ZTag size="small" :title="groups[0].name">
      <span class="block truncate">{{ groups[0].name }}</span>
    </ZTag>
    <ZPopover
      v-if="groups.length > 1"
      class="shrink-0"
      :trigger="canHover ? ['hover', 'click'] : 'click'"
      placement="top-start"
      :show-after="240"
    >
      <template #reference="{ open }">
        <button
          type="button"
          class="rounded-z-sm bg-transparent p-0 outline-none focus-visible:ring-2 focus-visible:ring-z-control-outline"
          :aria-label="t('fleetReauth.table.allGroupsAria', { count: groups.length })"
          :aria-expanded="open"
          aria-haspopup="dialog"
        >
          <ZTag size="small">
            +{{ groups.length - 1 }}
          </ZTag>
        </button>
      </template>
      <section
        role="dialog"
        :aria-label="t('fleetReauth.table.allGroupsAria', { count: groups.length })"
        class="p-3 text-z-xs text-z-text-secondary"
      >
        <ul class="m-0 grid list-none gap-1 p-0">
          <li v-for="group in groups" :key="group.id">
            {{ group.name }}
          </li>
        </ul>
      </section>
    </ZPopover>
  </div>
  <span v-else class="text-z-text-tertiary">{{ t('fleetReauth.table.ungrouped') }}</span>
</template>
