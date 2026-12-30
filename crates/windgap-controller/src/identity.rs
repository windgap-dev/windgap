//! Who is on the other end of a config stream.
//!
//! Each Gateway's proxies run under a service account of their own and send
//! a token of it, made for this audience only. The controller asks the API
//! server whose token it is and serves a Gateway only to its own account.
//!
//! The token also names the pod it was made for. The controller looks that
//! pod up and takes it only when it is one of the Deployment it runs for the
//! Gateway. Someone who can create pods in the namespace can still forge
//! such a pod: this narrows who gets in, it does not close the door.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use k8s_openapi::api::apps::v1::{Deployment, ReplicaSet};
use k8s_openapi::api::authentication::v1::{TokenReview, TokenReviewSpec, TokenReviewStatus};
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference};
use kube::api::{Api, PostParams};
use tonic::Status;
use tonic::metadata::MetadataMap;

use crate::deploy::{MANAGED_BY, MANAGED_BY_LABEL, resource_name};

/// The audience of the tokens the proxies send. A token made for anything
/// else, such as the API server, is refused.
pub const AUDIENCE: &str = "windgap-config";
const BEARER: &str = "Bearer ";
/// Longer than any service account token.
const MAX_TOKEN_BYTES: usize = 8192;
/// How long an answer of the API server is reused. A proxy that reconnects
/// to several replicas in a row costs one review each.
const CACHE_SECONDS: u64 = 60;
const CACHE_ENTRIES: usize = 1024;

/// Where the API server puts the pod a token was made for.
const POD_NAME: &str = "authentication.kubernetes.io/pod-name";
const POD_UID: &str = "authentication.kubernetes.io/pod-uid";

/// Namespace and name of a service account.
pub type Account = (String, String);

/// The pod a token was made for.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BoundPod {
    name: String,
    uid: String,
}

/// Why a caller was not taken: its own fault, or a check that could not run.
enum Refusal {
    Caller(&'static str),
    Unavailable,
}

#[tonic::async_trait]
pub trait Authenticator: Send + Sync {
    /// The service account a token belongs to.
    async fn account(&self, token: &str) -> Result<Account, Status>;
}

/// The token of a request, from its `authorization` header.
pub fn bearer(metadata: &MetadataMap) -> Result<&str, Status> {
    let missing = || Status::unauthenticated("a service account token is required");
    let value = metadata.get("authorization").ok_or_else(missing)?.to_str().map_err(|_| missing())?;
    let token = value.strip_prefix(BEARER).ok_or_else(missing)?;
    if token.is_empty() || token.len() > MAX_TOKEN_BYTES {
        return Err(missing());
    }
    Ok(token)
}

/// Whether `account` is the one the controller gave the proxies of a Gateway.
pub fn serves(account: &Account, gateway_namespace: &str, gateway_name: &str) -> bool {
    account.0 == gateway_namespace && account.1 == resource_name(gateway_name)
}

/// Reads the API server's answer about a token.
fn reviewed(status: Option<&TokenReviewStatus>) -> Result<(Account, BoundPod), &'static str> {
    let status = status.ok_or("the API server gave no answer")?;
    if status.authenticated != Some(true) {
        return Err("the token is not valid");
    }
    // An API server that ignores audiences answers without them. Its yes
    // would cover tokens made for other uses.
    if !status.audiences.iter().flatten().any(|audience| audience == AUDIENCE) {
        return Err("the token is not for the config stream");
    }
    let username = status.user.as_ref().and_then(|u| u.username.as_deref()).unwrap_or_default();
    let account = username.strip_prefix("system:serviceaccount:").and_then(|rest| rest.split_once(':'));
    let (namespace, name) = account.ok_or("the token is not a service account's")?;
    let extra = |key| status.user.as_ref()?.extra.as_ref()?.get(key)?.first().cloned();
    // A token from `kubectl create token` or a Secret names no pod.
    let pod = extra(POD_NAME).zip(extra(POD_UID)).ok_or("the token is not bound to a pod")?;
    Ok(((namespace.to_string(), name.to_string()), BoundPod { name: pod.0, uid: pod.1 }))
}

/// The owner that controls a resource, when it is of `kind`.
fn controller<'a>(metadata: &'a ObjectMeta, kind: &str) -> Option<&'a OwnerReference> {
    metadata.owner_references.iter().flatten().find(|owner| owner.controller == Some(true) && owner.kind == kind)
}

/// Whether the pod of a token is a proxy of `account`'s Gateway.
fn proxy_pod(account: &Account, bound: &BoundPod, pod: &Pod) -> Result<(), &'static str> {
    if pod.metadata.uid.as_deref() != Some(bound.uid.as_str()) {
        return Err("the token's pod is gone");
    }
    if pod.spec.as_ref().and_then(|spec| spec.service_account_name.as_deref()) != Some(account.1.as_str()) {
        return Err("the token's pod runs under another account");
    }
    let managed = pod.metadata.labels.as_ref().and_then(|labels| labels.get(MANAGED_BY_LABEL));
    if managed.map(String::as_str) != Some(MANAGED_BY) {
        return Err("the token's pod is not a proxy");
    }
    Ok(())
}

/// Whether `owner` is the Deployment the controller runs for `account`.
fn proxy_deployment(account: &Account, owner: &OwnerReference, deployment: &Deployment) -> Result<(), &'static str> {
    let labels = deployment.metadata.labels.as_ref();
    let ours = labels.and_then(|labels| labels.get(MANAGED_BY_LABEL)).map(String::as_str) == Some(MANAGED_BY);
    if owner.name != account.1 || deployment.metadata.uid.as_deref() != Some(owner.uid.as_str()) || !ours {
        return Err(NOT_OURS);
    }
    Ok(())
}

const NOT_OURS: &str = "the token's pod is not of the Gateway's Deployment";

/// When the API server was asked, and what it said.
type Answer = (Instant, Result<Account, &'static str>);

/// Asks the API server with a TokenReview.
pub struct TokenReviews {
    client: kube::Client,
    api: Api<TokenReview>,
    /// By token.
    cache: Mutex<HashMap<String, Answer>>,
}

impl TokenReviews {
    pub fn new(client: kube::Client) -> Self {
        Self { api: Api::all(client.clone()), client, cache: Mutex::default() }
    }

    /// Follows the pod of a token up to the Deployment that runs it.
    async fn attest(&self, account: &Account, bound: &BoundPod) -> Result<(), Refusal> {
        let namespace = account.0.as_str();
        let unavailable = |error: kube::Error| {
            tracing::warn!(%error, namespace, pod = bound.name, "looking up a proxy's pod failed");
            Refusal::Unavailable
        };
        let pods = Api::<Pod>::namespaced(self.client.clone(), namespace);
        let pod = pods.get_opt(&bound.name).await.map_err(unavailable)?;
        let pod = pod.ok_or(Refusal::Caller("the token's pod is gone"))?;
        proxy_pod(account, bound, &pod).map_err(Refusal::Caller)?;

        let owner = controller(&pod.metadata, "ReplicaSet").ok_or(Refusal::Caller(NOT_OURS))?;
        let sets = Api::<ReplicaSet>::namespaced(self.client.clone(), namespace);
        let set = sets.get_opt(&owner.name).await.map_err(unavailable)?.ok_or(Refusal::Caller(NOT_OURS))?;
        if set.metadata.uid.as_deref() != Some(owner.uid.as_str()) {
            return Err(Refusal::Caller(NOT_OURS));
        }

        let owner = controller(&set.metadata, "Deployment").ok_or(Refusal::Caller(NOT_OURS))?;
        let deployments = Api::<Deployment>::namespaced(self.client.clone(), namespace);
        let deployment = deployments.get_opt(&owner.name).await.map_err(unavailable)?;
        let deployment = deployment.ok_or(Refusal::Caller(NOT_OURS))?;
        proxy_deployment(account, owner, &deployment).map_err(Refusal::Caller)
    }
}

#[tonic::async_trait]
impl Authenticator for TokenReviews {
    async fn account(&self, token: &str) -> Result<Account, Status> {
        let fresh = Duration::from_secs(CACHE_SECONDS);
        let cached = {
            let cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
            cache.get(token).filter(|(at, _)| at.elapsed() < fresh).map(|(_, result)| result.clone())
        };
        let result = match cached {
            Some(result) => result,
            None => {
                let review = TokenReview {
                    spec: TokenReviewSpec { token: token.to_string(), audiences: Some(vec![AUDIENCE.to_string()]) },
                    ..TokenReview::default()
                };
                let answer = self.api.create(&PostParams::default(), &review).await.map_err(|error| {
                    tracing::warn!(%error, "token review failed");
                    Status::unavailable("the token could not be checked")
                })?;
                let result = match reviewed(answer.status.as_ref()) {
                    Ok((account, pod)) => match self.attest(&account, &pod).await {
                        Ok(()) => Ok(account),
                        Err(Refusal::Caller(reason)) => Err(reason),
                        // Not the caller's fault, so not remembered.
                        Err(Refusal::Unavailable) => {
                            return Err(Status::unavailable("the proxy's pod could not be checked"));
                        }
                    },
                    Err(reason) => Err(reason),
                };
                let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
                if cache.len() >= CACHE_ENTRIES {
                    cache.retain(|_, (at, _)| at.elapsed() < fresh);
                }
                if cache.len() < CACHE_ENTRIES {
                    cache.insert(token.to_string(), (Instant::now(), result.clone()));
                }
                result
            }
        };
        result.map_err(Status::unauthenticated)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::*;

    fn status(value: serde_json::Value) -> TokenReviewStatus {
        serde_json::from_value(value).unwrap()
    }

    fn account() -> Account {
        ("default".to_string(), "windgap-edge".to_string())
    }

    fn bound() -> BoundPod {
        BoundPod { name: "windgap-edge-abc".to_string(), uid: "pod-1".to_string() }
    }

    fn extra() -> serde_json::Value {
        json!({POD_NAME: ["windgap-edge-abc"], POD_UID: ["pod-1"]})
    }

    #[test]
    fn only_a_valid_token_for_this_audience_names_an_account() {
        let good = status(json!({
            "authenticated": true,
            "audiences": [AUDIENCE],
            "user": {"username": "system:serviceaccount:default:windgap-edge", "extra": extra()},
        }));
        assert_eq!(reviewed(Some(&good)), Ok((account(), bound())));

        // Made with `kubectl create token`: the right account, but no pod.
        let unbound = status(json!({
            "authenticated": true,
            "audiences": [AUDIENCE],
            "user": {"username": "system:serviceaccount:default:windgap-edge"},
        }));
        assert_eq!(reviewed(Some(&unbound)), Err("the token is not bound to a pod"));

        assert!(reviewed(None).is_err());
        assert!(reviewed(Some(&status(json!({"authenticated": false})))).is_err());
        // Valid, but made for the API server.
        let other_audience = status(json!({
            "authenticated": true,
            "audiences": ["https://kubernetes.default.svc"],
            "user": {"username": "system:serviceaccount:default:windgap-edge"},
        }));
        assert!(reviewed(Some(&other_audience)).is_err());
        let no_audience = status(json!({
            "authenticated": true,
            "user": {"username": "system:serviceaccount:default:windgap-edge"},
        }));
        assert!(reviewed(Some(&no_audience)).is_err());
        let person =
            status(json!({"authenticated": true, "audiences": [AUDIENCE], "user": {"username": "kubernetes-admin"}}));
        assert!(reviewed(Some(&person)).is_err());
    }

    #[test]
    fn only_a_pod_of_the_gateways_deployment_is_a_proxy() {
        let pod = |uid: &str, account: &str, managed: &str| -> Pod {
            serde_json::from_value(json!({
                "metadata": {"name": "windgap-edge-abc", "uid": uid, "labels": {MANAGED_BY_LABEL: managed}},
                "spec": {"serviceAccountName": account, "containers": []},
            }))
            .unwrap()
        };
        assert_eq!(proxy_pod(&account(), &bound(), &pod("pod-1", "windgap-edge", MANAGED_BY)), Ok(()));
        // A new pod that took the name of the one the token was made for.
        assert!(proxy_pod(&account(), &bound(), &pod("pod-2", "windgap-edge", MANAGED_BY)).is_err());
        assert!(proxy_pod(&account(), &bound(), &pod("pod-1", "default", MANAGED_BY)).is_err());
        assert!(proxy_pod(&account(), &bound(), &pod("pod-1", "windgap-edge", "someone")).is_err());

        let deployment = |uid: &str, managed: &str| -> Deployment {
            serde_json::from_value(json!({
                "metadata": {"name": "windgap-edge", "uid": uid, "labels": {MANAGED_BY_LABEL: managed}},
            }))
            .unwrap()
        };
        let owner = |name: &str| -> OwnerReference {
            serde_json::from_value(json!({
                "apiVersion": "apps/v1", "kind": "Deployment", "name": name, "uid": "dep-1", "controller": true,
            }))
            .unwrap()
        };
        assert_eq!(proxy_deployment(&account(), &owner("windgap-edge"), &deployment("dep-1", MANAGED_BY)), Ok(()));
        // Another Gateway's Deployment, one made again since, and one that is not the controller's.
        assert!(proxy_deployment(&account(), &owner("windgap-other"), &deployment("dep-1", MANAGED_BY)).is_err());
        assert!(proxy_deployment(&account(), &owner("windgap-edge"), &deployment("dep-2", MANAGED_BY)).is_err());
        assert!(proxy_deployment(&account(), &owner("windgap-edge"), &deployment("dep-1", "someone")).is_err());

        // Only an owner that controls counts, and only of the kind asked for.
        let metadata: ObjectMeta = serde_json::from_value(json!({"ownerReferences": [
            {"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "watcher", "uid": "a"},
            {"apiVersion": "apps/v1", "kind": "ReplicaSet", "name": "set", "uid": "b", "controller": true},
        ]}))
        .unwrap();
        assert_eq!(controller(&metadata, "ReplicaSet").map(|owner| owner.name.as_str()), Some("set"));
        assert!(controller(&metadata, "Deployment").is_none());
    }

    /// An API server that answers from a table, by path, and counts what it
    /// is asked. A path that is not in the table is not found.
    #[derive(Default)]
    struct FakeApi {
        answers: Mutex<HashMap<String, (u16, serde_json::Value)>>,
        requests: std::sync::atomic::AtomicUsize,
    }

    const REVIEWS: &str = "/apis/authentication.k8s.io/v1/tokenreviews";
    const POD: &str = "/api/v1/namespaces/default/pods/windgap-edge-abc";
    const SET: &str = "/apis/apps/v1/namespaces/default/replicasets/windgap-edge-5d";
    const DEPLOYMENT: &str = "/apis/apps/v1/namespaces/default/deployments/windgap-edge";

    impl FakeApi {
        /// A cluster with one proxy pod of the Gateway default/edge, and a
        /// token review that names it.
        fn with_a_proxy() -> Arc<Self> {
            let owner = |kind: &str, name: &str, uid: &str| json!([{"apiVersion": "apps/v1", "kind": kind, "name": name, "uid": uid, "controller": true}]);
            let api = Arc::new(Self::default());
            api.set(
                REVIEWS,
                201,
                json!({
                    "apiVersion": "authentication.k8s.io/v1", "kind": "TokenReview", "spec": {"token": "t"},
                    "status": {
                        "authenticated": true,
                        "audiences": [AUDIENCE],
                        "user": {"username": "system:serviceaccount:default:windgap-edge", "extra": extra()},
                    },
                }),
            );
            api.set(
                POD,
                200,
                json!({
                    "apiVersion": "v1", "kind": "Pod",
                    "metadata": {
                        "name": "windgap-edge-abc", "namespace": "default", "uid": "pod-1",
                        "labels": {MANAGED_BY_LABEL: MANAGED_BY},
                        "ownerReferences": owner("ReplicaSet", "windgap-edge-5d", "set-1"),
                    },
                    "spec": {"serviceAccountName": "windgap-edge", "containers": []},
                }),
            );
            api.set(
                SET,
                200,
                json!({
                    "apiVersion": "apps/v1", "kind": "ReplicaSet",
                    "metadata": {
                        "name": "windgap-edge-5d", "namespace": "default", "uid": "set-1",
                        "ownerReferences": owner("Deployment", "windgap-edge", "dep-1"),
                    },
                }),
            );
            api.set(
                DEPLOYMENT,
                200,
                json!({
                    "apiVersion": "apps/v1", "kind": "Deployment",
                    "metadata": {
                        "name": "windgap-edge", "namespace": "default", "uid": "dep-1",
                        "labels": {MANAGED_BY_LABEL: MANAGED_BY},
                    },
                }),
            );
            api
        }

        fn set(&self, path: &str, status: u16, body: serde_json::Value) {
            self.answers.lock().unwrap().insert(path.to_string(), (status, body));
        }

        /// Changes one value of an answer. `pointer` is a JSON pointer.
        fn change(&self, path: &str, pointer: &str, value: serde_json::Value) {
            let mut answers = self.answers.lock().unwrap();
            *answers.get_mut(path).unwrap().1.pointer_mut(pointer).unwrap() = value;
        }

        fn remove(&self, path: &str) {
            self.answers.lock().unwrap().remove(path);
        }

        fn fail(&self, path: &str) {
            let failure = json!({"kind": "Status", "apiVersion": "v1", "status": "Failure", "code": 500});
            self.set(path, 500, failure);
        }

        fn requests(&self) -> usize {
            self.requests.load(std::sync::atomic::Ordering::Relaxed)
        }

        fn reviews(self: &Arc<Self>) -> TokenReviews {
            let api = self.clone();
            let service = tower::service_fn(move |request: http::Request<kube::client::Body>| {
                let api = api.clone();
                async move {
                    api.requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let missing = json!({
                        "kind": "Status", "apiVersion": "v1", "status": "Failure", "reason": "NotFound", "code": 404,
                    });
                    let found = api.answers.lock().unwrap().get(request.uri().path()).cloned();
                    let (status, body) = found.unwrap_or((404, missing));
                    let body = kube::client::Body::from(serde_json::to_vec(&body).unwrap());
                    Ok::<_, std::convert::Infallible>(http::Response::builder().status(status).body(body).unwrap())
                }
            });
            TokenReviews::new(kube::Client::new(service, "default"))
        }
    }

    /// The reason a token was refused, or the code when the check could not run.
    async fn refused(reviews: &TokenReviews) -> String {
        let status = reviews.account("token").await.expect_err("a refusal");
        match status.code() {
            tonic::Code::Unauthenticated => status.message().to_string(),
            code => format!("{code:?}"),
        }
    }

    #[tokio::test]
    async fn the_token_of_a_proxy_pod_is_taken_and_remembered() {
        let api = FakeApi::with_a_proxy();
        let reviews = api.reviews();
        assert_eq!(reviews.account("token").await.unwrap(), account());
        // The review, the pod, its ReplicaSet and its Deployment.
        assert_eq!(api.requests(), 4);
        assert_eq!(reviews.account("token").await.unwrap(), account());
        assert_eq!(api.requests(), 4);
        // Another token is another question.
        assert_eq!(reviews.account("second").await.unwrap(), account());
        assert_eq!(api.requests(), 8);
    }

    #[tokio::test]
    async fn a_pod_that_is_not_of_the_gateways_deployment_is_refused() {
        // Made by hand under the proxies' account, with their labels.
        let api = FakeApi::with_a_proxy();
        api.change(POD, "/metadata/ownerReferences", json!([]));
        let reviews = api.reviews();
        assert_eq!(refused(&reviews).await, NOT_OURS);
        // A refusal is remembered too.
        let asked = api.requests();
        assert_eq!(refused(&reviews).await, NOT_OURS);
        assert_eq!(api.requests(), asked);

        let api = FakeApi::with_a_proxy();
        api.remove(POD);
        assert_eq!(refused(&api.reviews()).await, "the token's pod is gone");

        // A new pod with the name of the one the token was made for.
        let api = FakeApi::with_a_proxy();
        api.change(POD, "/metadata/uid", json!("pod-2"));
        assert_eq!(refused(&api.reviews()).await, "the token's pod is gone");

        let api = FakeApi::with_a_proxy();
        api.change(POD, "/spec/serviceAccountName", json!("default"));
        assert_eq!(refused(&api.reviews()).await, "the token's pod runs under another account");

        // Owners that are named but do not exist, or are not the ones named.
        let api = FakeApi::with_a_proxy();
        api.remove(SET);
        assert_eq!(refused(&api.reviews()).await, NOT_OURS);
        let api = FakeApi::with_a_proxy();
        api.change(SET, "/metadata/uid", json!("set-2"));
        assert_eq!(refused(&api.reviews()).await, NOT_OURS);
        let api = FakeApi::with_a_proxy();
        api.change(SET, "/metadata/ownerReferences/0/controller", json!(false));
        assert_eq!(refused(&api.reviews()).await, NOT_OURS);
        let api = FakeApi::with_a_proxy();
        api.remove(DEPLOYMENT);
        assert_eq!(refused(&api.reviews()).await, NOT_OURS);
        let api = FakeApi::with_a_proxy();
        api.change(DEPLOYMENT, "/metadata/uid", json!("dep-2"));
        assert_eq!(refused(&api.reviews()).await, NOT_OURS);

        // A Deployment that someone else made in the namespace.
        let api = FakeApi::with_a_proxy();
        api.change(DEPLOYMENT, "/metadata/labels", json!({}));
        assert_eq!(refused(&api.reviews()).await, NOT_OURS);

        // The token of another kind of caller never reaches the pod check.
        let api = FakeApi::with_a_proxy();
        api.change(REVIEWS, "/status/user/extra", json!({}));
        assert_eq!(refused(&api.reviews()).await, "the token is not bound to a pod");
        assert_eq!(api.requests(), 1);
    }

    #[tokio::test]
    async fn a_check_that_cannot_run_is_not_held_against_the_proxy() {
        for path in [REVIEWS, POD, SET, DEPLOYMENT] {
            let api = FakeApi::with_a_proxy();
            let working = api.answers.lock().unwrap()[path].clone();
            api.fail(path);
            let reviews = api.reviews();
            assert_eq!(refused(&reviews).await, "Unavailable", "{path}");
            // Asked again once the API server answers.
            api.set(path, working.0, working.1);
            assert_eq!(reviews.account("token").await.unwrap(), account(), "{path}");
        }
    }

    #[test]
    fn an_account_gets_only_its_own_gateway() {
        let account = ("default".to_string(), "windgap-edge".to_string());
        assert!(serves(&account, "default", "edge"));
        assert!(!serves(&account, "default", "edge-tls"));
        assert!(!serves(&account, "other", "edge"));
        // Not the namespace's default account, whatever the Gateway is called.
        assert!(!serves(&("default".to_string(), "default".to_string()), "default", "default"));
    }

    #[test]
    fn the_token_comes_from_the_authorization_header() {
        let mut metadata = MetadataMap::new();
        assert!(bearer(&metadata).is_err());
        metadata.insert("authorization", "Basic abc".parse().unwrap());
        assert!(bearer(&metadata).is_err());
        metadata.insert("authorization", "Bearer ".parse().unwrap());
        assert!(bearer(&metadata).is_err());
        metadata.insert("authorization", "Bearer abc.def.ghi".parse().unwrap());
        assert_eq!(bearer(&metadata).unwrap(), "abc.def.ghi");
    }
}
