"""Describe the synthetic site that the shared ``client`` fixture builds.

``conftest.py`` creates a table for each entity type below, and the mutation
tests check the identifiers the server generates for them. Keep this in a
plain module so test modules can import it for parametrization.
"""

# Entity types whose omitted ``code`` the server fills in as ``New {label} {id}``.
GENERATED_CODE_LABELS = {
    "Asset": "Asset", "Shot": "Shot", "Version": "Version",
    "Sequence": "Sequence", "Episode": "Episode", "Playlist": "Playlist",
    "Level": "Level", "Cut": "Cut", "CutItem": "Cut Item",
    "PublishedFile": "Published File", "Composition": "Composition", "Performer": "Performer",
    "MocapPass": "Mocap Pass", "MocapSetup": "Mocap Setup",
    "MocapTake": "Mocap Take", "MocapTakeRange": "Mocap Take Range",
    "Routine": "Mocap Routine",
    "FilesystemLocation": "FilesystemLocation", "PipelineConfiguration": "Pipeline Configuration",
}
