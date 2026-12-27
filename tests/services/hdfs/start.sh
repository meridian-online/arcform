#!/bin/bash
# One HDFS name node and one data node in one container, both reached over HTTP. The name
# node sends a client to the data node by the name and port set here, so those are the ones
# published on the host. scripts/test-services.sh passes this file's text to the container.
set -eu
cat >"$HADOOP_CONF_DIR/core-site.xml" <<XML
<configuration>
  <property><name>fs.defaultFS</name><value>hdfs://localhost:8020</value></property>
</configuration>
XML
cat >"$HADOOP_CONF_DIR/hdfs-site.xml" <<XML
<configuration>
  <property><name>dfs.replication</name><value>1</value></property>
  <property><name>dfs.namenode.name.dir</name><value>/tmp/hdfs/name</value></property>
  <property><name>dfs.datanode.data.dir</name><value>/tmp/hdfs/data</value></property>
  <property><name>dfs.namenode.http-address</name><value>0.0.0.0:9870</value></property>
  <property><name>dfs.datanode.hostname</name><value>$HDFS_ADDRESS</value></property>
  <property><name>dfs.datanode.http.address</name><value>0.0.0.0:$HDFS_DATA_PORT</value></property>
</configuration>
XML
hdfs namenode -format -nonInteractive
hdfs datanode &
exec hdfs namenode
