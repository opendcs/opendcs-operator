use std::collections::BTreeMap;

use crate::api::{
    constants::TSDB_GROUP,
    v1::tsdb::database::{MigrationState, OpenDcsDatabase, OpenDcsDatabaseStatus},
};
use anyhow::Result;
use chrono::Utc;
use k8s_openapi::{
    api::{
        batch::v1::{Job, JobSpec},
        core::v1::{
            Container, EnvVar, EnvVarSource, Pod, PodSpec, PodTemplateSpec, SecretKeySelector,
            SecretVolumeSource, SecurityContext, Volume, VolumeMount,
        },
    },
    apimachinery::pkg::apis::meta::v1::OwnerReference,
};
use kube::{
    Api, Client, Resource, ResourceExt,
    api::{ListParams, ObjectMeta, Patch, PatchParams},
};
use tracing::info;

pub struct MigrationJob {
    database: OpenDcsDatabase,
    owner_ref: OwnerReference,
    job: Option<Job>,
    name: String,
    namespace: String,
    job_name: String,
    status: Option<OpenDcsDatabaseStatus>,
    state: Option<MigrationState>,
    client: Client,
}

impl MigrationJob {
    pub async fn from(database: &OpenDcsDatabase, client: &Client) -> MigrationJob {
        let job_name = format!("{}-database-migration", database.name_any());
        let jobs: Api<Job> = Api::namespaced(
            client.clone(),
            &database.namespace().unwrap_or("default".to_string()),
        );

        let search = ListParams::default().labels(&format!("migration-job={}", &job_name));
        let job_list = jobs
            .list(&search)
            .await
            .expect("unable to search jobs")
            .items;

        let job = match job_list.first() {
            Some(j) => Some(j.clone()),
            None => None,
        };

        MigrationJob {
            client: client.clone(),
            database: database.clone(),
            owner_ref: database.controller_owner_ref(&()).unwrap(),
            job: job,
            name: database.name_any().clone(),
            namespace: database.namespace().unwrap_or("default".to_string()),
            job_name: job_name.clone(),
            status: database.status.clone(),
            state: database.status.as_ref().and_then(|s| s.state.clone()),
        }
    }

    pub async fn reconcile(&self) -> Result<(MigrationState, MigrationState)> {
        let status = self.status.as_ref();
        let schema_version = self.database.spec.schema_version.clone();
        match status {
            Some(status) if status.state == None => self.create_job().await,
            Some(status)
                if status.state == Some(MigrationState::Ready)
                    && status.applied_schema_version != Some(schema_version) =>
            {
                self.create_job().await
            }
            None => self.create_job().await,
            _ => self.check_job().await,
        }
    }

    pub async fn create_job(&self) -> Result<(MigrationState, MigrationState)> {
        let pods: Api<Pod> = Api::namespaced(self.client.clone(), &self.namespace);
        let active_pods = pods
            .list(&ListParams::default().labels(&format!(
                "{}/for-database={}",
                TSDB_GROUP.as_str(),
                self.name
            )))
            .await?;
        if active_pods.items.len() > 0 {
            return Ok((
                MigrationState::PreparingToMigrate,
                MigrationState::PreparingToMigrate,
            ));
        }
        info!(
            "Creating schema migration job for {}/{}",
            &self.namespace, &self.name
        );
        let old_state = self.state.clone().unwrap_or(MigrationState::Fresh);
        let mut env: Vec<EnvVar> = Vec::new();
        self.database.spec.placeholders.iter().for_each(|(k, v)| {
            info!("Adding {k}={v}");
            env.push(EnvVar {
                name: format!("placeholder_{}", k),
                value: Some(v.clone()),
                value_from: None,
            });
        });
        env.push(EnvVar {
            name: "DATABASE_URL".to_string(),
            value_from: Some(EnvVarSource {
                secret_key_ref: Some(SecretKeySelector {
                    key: "jdbc-uri".to_string(),
                    name: self.database.spec.database_secret.clone(),
                    optional: Some(true),
                }),
                ..Default::default()
            }),
            ..Default::default()
        });
        env.push(EnvVar {
            name: "MIGRATION_USER_FILE".to_string(),
            value: Some("/secrets/db-admin/username".to_string()),
            ..Default::default()
        });
        env.push(EnvVar {
            name: "MIGRATION_PASSWORD_FILE".to_string(),
            value: Some("/secrets/db-admin/password".to_string()),
            ..Default::default()
        });
        env.push(EnvVar {
            name: "APP_USER_FILE".to_string(),
            value: Some("/secrets/db-app/username".to_string()),
            ..Default::default()
        });
        env.push(EnvVar {
            name: "APP_PASSWORD_FILE".to_string(),
            value: Some("/secrets/db-app/password".to_string()),
            ..Default::default()
        });
        env.push(EnvVar {
            name: "DATABASE_TYPE".to_string(),
            value: Some("OpenDCS-Postgres".to_string()),
            ..Default::default()
        });
        env.push(EnvVar {
            name: "DATABASE_IMPLEMENTATION".to_string(),
            value: Some("OpenDCS-Postgres".to_string()),
            ..Default::default()
        });
        env.push(EnvVar {
            name: "DATATYPE_STANDARD".to_string(),
            value: Some("CWMS".to_string()),
            ..Default::default()
        });
        env.push(EnvVar {
            name: "KEYGENERATOR".to_string(),
            value: Some("decodes.sql.SequenceKeyGenerator".to_string()),
            ..Default::default()
        });
        
        env.push(EnvVar {
            name: "KEYGENERATOR".to_string(),
            value: Some("decodes.sql.SequenceKeyGenerator".to_string()),
            ..Default::default()
        });
        let dt = Utc::now().format("%Y%m%d%Y%H%M%S");
        let job_name = format!("{}-database-migration-{}", &self.name, &dt);
        let job = Job {
            metadata: ObjectMeta {
                name: Some(job_name.clone()),
                namespace: Some(self.namespace.clone()),
                owner_references: Some(vec![self.owner_ref.clone()]),
                labels: Some(BTreeMap::from([(
                    "migration-job".into(),
                    self.job_name.clone(),
                )])),
                ..Default::default()
            },
            spec: Some(JobSpec {
                template: PodTemplateSpec {
                    metadata: Some(ObjectMeta {
                        name: Some(job_name.clone()),
                        namespace: Some(self.namespace.clone()),
                        owner_references: Some(vec![self.owner_ref.clone()]),
                        labels: Some(BTreeMap::from([(
                            "migration-job".into(),
                            self.job_name.clone(),
                        )])),
                        ..Default::default()
                    }),
                    spec: Some(PodSpec {
                        containers: vec![Container {
                            name: "schema-migration".to_string(),
                            image: Some(self.database.spec.schema_version.clone()),
                            security_context: Some(SecurityContext {
                                allow_privilege_escalation: Some(false),
                                ..Default::default()
                            }),
                            env: Some(env),
                            volume_mounts: Some(vec![
                                VolumeMount {
                                    name: "db-admin".to_string(),
                                    mount_path: "/secrets/db-admin".to_string(),
                                    ..Default::default()
                                },
                                VolumeMount {
                                    name: "db-app".to_string(),
                                    mount_path: "/secrets/db-app".to_string(),
                                    ..Default::default()
                                },
                            ]),
                            ..Default::default()
                        }],
                        volumes: Some(vec![
                            Volume {
                                name: "db-admin".to_string(),
                                secret: Some(SecretVolumeSource {
                                    secret_name: Some(self.database.spec.database_secret.clone()),
                                    optional: Some(false),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                            Volume {
                                name: "db-app".to_string(),
                                secret: Some(SecretVolumeSource {
                                    secret_name: Some(format!(
                                        "{}-app-user",
                                        self.owner_ref.name.clone()
                                    )),
                                    optional: Some(false),
                                    ..Default::default()
                                }),
                                ..Default::default()
                            },
                        ]),
                        restart_policy: Some("Never".to_string()),
                        ..Default::default()
                    }),
                },
                ..Default::default()
            }),
            status: None,
        };
        let patch_name = "database-controller";
        let pp = PatchParams::apply(patch_name);
        let jobs: Api<Job> = Api::namespaced(self.client.clone(), &self.namespace);
        jobs.patch(&job.name_any(), &pp, &Patch::Apply(job)).await?;
        /*let events: Api<Event> =Api::namespaced(self.client.clone(), &self.namespace);
        events.create( &PostParams {
            dry_run: false,
            ..Default::default()
        }, &Event {
            metadata: ObjectMeta {
                name: Some("State".to_string()), // TODO: needs randomness must be unique
                namespace: Some(self.namespace.clone()),
                owner_references: Some(vec![self.owner_ref.clone()]),
                ..Default::default()
            },
            action: Some("Migration Job created.".to_string()),
            message: Some("Migration Job created.".to_string()),
            ..Default::default()
        }).await?;*/
        Ok((old_state, MigrationState::Fresh))
    }

    pub async fn check_job(&self) -> Result<(MigrationState, MigrationState)> {
        info!(
            "Checking on schema migration job for {}/{}",
            &self.namespace, &self.name
        );
        let old_state = self.state.clone().unwrap_or(MigrationState::Fresh);
        match &self.job {
            Some(job) => {
                let status = job.status.as_ref().unwrap();
                let ready = status.ready.unwrap_or(0);
                let success = status.succeeded.unwrap_or(0);
                if ready > 0 {
                    Ok((old_state, MigrationState::Migrating))
                } else if success > 0 {
                    Ok((old_state, MigrationState::Ready))
                } else {
                    Ok((old_state, MigrationState::PreparingToMigrate))
                }
            }
            None => Ok((old_state, MigrationState::Fresh)),
        }
    }
}
