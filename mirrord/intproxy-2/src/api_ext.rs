use mirrord_protocol::ResponseError;
use mirrord_protocol_api::client::ClientError;

pub trait ClientResultExt<T>: Sized {
    fn extract_response_err(self) -> Result<Result<T, ResponseError>, ClientError>;
}

impl<T> ClientResultExt<T> for Result<T, ClientError> {
    fn extract_response_err(self) -> Result<Result<T, ResponseError>, ClientError> {
        match self {
            Ok(resp) => Ok(Ok(resp)),
            Err(ClientError::Response(resp_err)) => Ok(Err(resp_err)),
            Err(other_error) => Err(other_error),
        }
    }
}
