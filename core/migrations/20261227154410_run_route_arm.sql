-- The router's A/B arm of a run: 'apply' (launched on the advice) or 'default' (left as
-- configured). NULL when the run was in no A/B: ab_fraction 0, a resume, or never routed.
ALTER TABLE runs ADD COLUMN route_arm TEXT;
