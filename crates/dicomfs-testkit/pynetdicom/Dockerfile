FROM python@sha256:168d3a5d10f2152f8e8d77b6843ac82c22a846cfefeef7afdf9aa630404e82a7
ENV PIP_DISABLE_PIP_VERSION_CHECK=1 PIP_ROOT_USER_ACTION=ignore
COPY requirements.txt /scp/
RUN pip install --no-cache-dir --no-deps --only-binary :all: --require-hashes -r /scp/requirements.txt \
    && mkdir /data /tls
COPY scp.py /scp/
USER nobody
EXPOSE 11112
ENTRYPOINT ["python3", "-I", "/scp/scp.py"]
