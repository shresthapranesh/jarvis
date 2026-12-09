import {createFileRoute, redirect} from '@tanstack/react-router';

// Folded into another section when Settings was regrouped; kept so old links land.
export const Route = createFileRoute('/settings/config')({
  beforeLoad: () => {
    throw redirect({to: '/settings/advanced', replace: true});
  },
});
