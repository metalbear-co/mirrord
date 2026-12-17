#![cfg(test)]

use http_body_util::{BodyExt, Empty};
use hyper::{
    Request,
    client::{conn, conn::http1::SendRequest},
};
use k8s_openapi::api::core::v1::Pod;
use kube::Api;
use rstest::fixture;

use crate::utils::{
    KubeClient,
    client::kube_client,
    images::PYTEST_IMAGE,
    kube_service::KubeService,
    services::{TestWorkloadType, internal_service},
};

/// Create a new [`KubeService`] and related Kubernetes resources. The resources will be deleted
/// when the returned service is dropped, unless it is dropped during panic.
/// This behavior can be changed, see
/// [`PRESERVE_FAILED_ENV_NAME`](crate::utils::PRESERVE_FAILED_ENV_NAME).
///
/// * `randomize_name` - whether a random suffix should be added to the end of the resource names
#[fixture]
pub async fn ipv6_service(
    #[default("default")] namespace: &str,
    #[default("NodePort")] service_type: &str,
    #[default(PYTEST_IMAGE)] image: &str,
    #[default("http-echo")] service_name: &str,
    #[default(true)] randomize_name: bool,
    #[future] kube_client: KubeClient,
) -> KubeService {
    Box::pin(internal_service(
        namespace,
        service_type,
        image,
        service_name,
        randomize_name,
        kube_client.await,
        serde_json::json!([
            {
              "name": "HOST",
              "value": "::"
            }
        ]),
        None,
        None,
        true,
        TestWorkloadType::Deployment,
    ))
    .await
}

/// Send an HTTP request using the referenced `request_sender`, with the provided `method`,
/// then verify a success status code, and the `expected_body`.
///
/// # Panics
/// - If the request cannot be sent.
/// - If the response's code is not OK
/// - If the response's body is not `expected_body`.
pub async fn send_request_with_method(
    method: &str,
    expected_body: &str,
    request_sender: &mut SendRequest<Empty<hyper::body::Bytes>>,
) {
    let req = Request::builder()
        .method(method)
        .header("Host", "::")
        .body(Empty::<hyper::body::Bytes>::new())
        .unwrap();

    println!("Request: {:?}", req);

    let res = request_sender.send_request(req).await.unwrap();
    println!("Response: {:?}", res);
    assert_eq!(res.status(), hyper::StatusCode::OK);
    let bytes = res.collect().await.unwrap().to_bytes();
    let response_string = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(response_string, expected_body);
}

/// Create a portforward to the pod of the test service, and send HTTP requests over it.
/// Send four HTTP request (GET, POST, PUT, DELETE), verify OK status, and a response body
/// that is the used method - the response format of the local test app, for steal sessions.
///
/// # Panics
/// - If a request cannot be sent.
/// - If a response's code is not OK
/// - If a response's body is not the method's name.
pub async fn portforward_http_requests(api: &Api<Pod>, service: KubeService) {
    portforward_http_requests_with_body(api, service, ToOwned::to_owned).await;
}

/// Same as [`portforward_http_requests`], but with custom expected response bodies, and a
/// fresh connection per request - in mirror sessions the responses come from the deployed
/// remote app, whose body format differs from the local test app's, and which closes the
/// connection after every response.
pub async fn portforward_http_requests_with_body<F: Fn(&str) -> String>(
    api: &Api<Pod>,
    service: KubeService,
    expected_body: F,
) {
    for method in ["GET", "POST", "PUT", "DELETE"] {
        let mut portforwarder = api
            .portforward(&service.pod_name, &[80])
            .await
            .expect("Failed to start portforward to test pod");

        let stream = portforwarder.take_stream(80).unwrap();
        let stream = hyper_util::rt::TokioIo::new(stream);

        let (mut request_sender, connection) = conn::http1::handshake(stream).await.unwrap();
        tokio::spawn(async move {
            if let Err(err) = connection.await {
                eprintln!("Error in connection from test function to deployed test app {err:#?}");
            }
        });
        send_request_with_method(method, &expected_body(method), &mut request_sender).await;
    }
}
